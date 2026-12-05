//! Production [`BucketBackend`] implementation bridging [`super::BucketFs`] onto
//! `rvisor-worker-pager`'s external bucket IPC (`HeadExternal`, `ListExternal`,
//! `ResolveExternal`, `PutExternal`, `DeleteExternal`).

use core::sync::atomic::{AtomicU64, Ordering};
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvisor_blob::{ExternalListPage, ExternalPin};
use rvisor_protocol::JobId;
use rvisor_ring::RingError;
use rvisor_worker_pager::{ErrorCode, PagerClient, PagerError, ResolvedRange};

use super::backend::{
    BucketBackend, BucketError, BucketListEntry, BucketListPage, BucketObjectMeta, BucketPin,
    ResolvedBucketRange,
};

/// Default `max_keys` page cap applied when a caller passes `max_keys: None` to
/// [`PagerBucketBackend::list_objects`].
///
/// Keeps each `ExternalList` response comfortably inside the 128 KiB pager ring frame limit
/// while [`super::BucketFs`] paginates seamlessly via `continuation_token`.
pub const DEFAULT_PAGER_LIST_MAX_KEYS: u32 = 256;

/// Maximum number of times an idempotent bucket operation is retried after reconnecting to
/// a restarted `rvisor-worker-pager` daemon.
pub const MAX_OP_RETRIES_AFTER_RECONNECT: u32 = 2;

/// Reconnect and exponential-backoff settings for [`PagerBucketBackend`] when connected to
/// `rvisor-worker-pager` over a Unix domain socket.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PagerBucketReconnectConfig {
    /// Maximum reconnect attempts per disconnect before surfacing an error.
    pub max_attempts: u32,
    /// Initial delay before retrying a failed reconnect attempt.
    pub initial_backoff: Duration,
    /// Cap for exponential backoff between reconnect attempts.
    pub max_backoff: Duration,
}

impl Default for PagerBucketReconnectConfig {
    fn default() -> Self {
        Self {
            max_attempts: 32,
            initial_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(100),
        }
    }
}

impl PagerBucketReconnectConfig {
    /// Validate that the reconnect configuration has at least one attempt and a coherent
    /// backoff range.
    pub fn validate(&self) -> Result<(), BucketError> {
        if self.max_attempts == 0 {
            return Err(BucketError::InvalidArgument(
                "PagerBucketReconnectConfig.max_attempts must be at least 1".to_owned(),
            ));
        }
        if self.initial_backoff > self.max_backoff {
            return Err(BucketError::InvalidArgument(format!(
                "PagerBucketReconnectConfig.initial_backoff ({:?}) exceeds max_backoff ({:?})",
                self.initial_backoff, self.max_backoff
            )));
        }
        Ok(())
    }

    /// Compute the capped exponential backoff delay for zero-based retry `attempt`.
    pub fn backoff_for_attempt(&self, attempt: u32) -> Duration {
        let shift = attempt.min(30);
        let mult = 1u32 << shift;
        self.initial_backoff
            .saturating_mul(mult)
            .min(self.max_backoff)
    }
}

#[derive(Clone, Debug)]
struct ReconnectTarget {
    job_id: JobId,
    socket_path: PathBuf,
    config: PagerBucketReconnectConfig,
}

/// [`BucketBackend`] backed by `rvisor-worker-pager`'s external bucket IPC.
///
/// Supports two construction modes:
/// - [`Self::from_client`]: shares an existing `Arc<Mutex<PagerClient>>` with zero extra
///   socket or shared-memory ring overhead.
/// - [`Self::connect_unix`] / [`Self::connect_unix_with_reconnect`]: owns a dedicated pager
///   session that transparently reconnects with bounded exponential backoff if the pager
///   daemon restarts.
#[derive(Debug)]
pub struct PagerBucketBackend {
    client: Arc<Mutex<PagerClient>>,
    reconnect_target: Option<ReconnectTarget>,
    reconnect_count: AtomicU64,
    default_list_max_keys: u32,
}

impl PagerBucketBackend {
    /// Construct a [`PagerBucketBackend`] sharing an existing [`PagerClient`].
    ///
    /// No automatic reconnect is performed on disconnect; callers managing a shared client
    /// handle session lifecycle externally.
    pub fn from_client(client: Arc<Mutex<PagerClient>>) -> Self {
        Self {
            client,
            reconnect_target: None,
            reconnect_count: AtomicU64::new(0),
            default_list_max_keys: DEFAULT_PAGER_LIST_MAX_KEYS,
        }
    }

    /// Connect a dedicated [`PagerClient`] to `rvisor-worker-pager` at `socket_path` using
    /// [`PagerBucketReconnectConfig::default`].
    pub fn connect_unix(job_id: JobId, socket_path: impl AsRef<Path>) -> Result<Self, BucketError> {
        Self::connect_unix_with_reconnect(
            job_id,
            socket_path,
            PagerBucketReconnectConfig::default(),
        )
    }

    /// Connect a dedicated [`PagerClient`] to `rvisor-worker-pager` at `socket_path` with
    /// explicit reconnect and backoff settings.
    pub fn connect_unix_with_reconnect(
        job_id: JobId,
        socket_path: impl AsRef<Path>,
        reconnect: PagerBucketReconnectConfig,
    ) -> Result<Self, BucketError> {
        reconnect.validate()?;
        let path = socket_path.as_ref().to_path_buf();
        let client = PagerClient::connect_unix(job_id, &path)
            .map_err(|err| map_pager_error(err, None, None))?;
        Ok(Self {
            client: Arc::new(Mutex::new(client)),
            reconnect_target: Some(ReconnectTarget {
                job_id,
                socket_path: path,
                config: reconnect,
            }),
            reconnect_count: AtomicU64::new(0),
            default_list_max_keys: DEFAULT_PAGER_LIST_MAX_KEYS,
        })
    }

    /// Override the default `max_keys` page cap applied when `list_objects` is called with
    /// `max_keys: None`.
    pub fn with_list_page_cap(mut self, max_keys: u32) -> Self {
        self.default_list_max_keys = max_keys.max(1);
        self
    }

    /// Return the number of successful transparent reconnects performed by this backend.
    pub fn reconnect_count(&self) -> u64 {
        self.reconnect_count.load(Ordering::Acquire)
    }

    /// Borrow the underlying shared [`PagerClient`] mutex.
    pub fn client(&self) -> &Arc<Mutex<PagerClient>> {
        &self.client
    }

    fn with_retry<T>(
        &self,
        mut op: impl FnMut(&mut PagerClient) -> Result<T, PagerError>,
    ) -> Result<T, PagerError> {
        let mut guard = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let mut retries = 0u32;
        loop {
            match op(&mut guard) {
                Ok(val) => return Ok(val),
                Err(err) if is_disconnect_error(&err) => {
                    let Some(target) = &self.reconnect_target else {
                        return Err(err);
                    };
                    if retries >= MAX_OP_RETRIES_AFTER_RECONNECT {
                        return Err(err);
                    }
                    self.reconnect_locked(&mut guard, target)?;
                    retries += 1;
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn reconnect_locked(
        &self,
        guard: &mut PagerClient,
        target: &ReconnectTarget,
    ) -> Result<(), PagerError> {
        guard.close();
        let mut last_err = None;
        for attempt in 0..target.config.max_attempts {
            match PagerClient::connect_unix(target.job_id, &target.socket_path) {
                Ok(new_client) => {
                    *guard = new_client;
                    self.reconnect_count.fetch_add(1, Ordering::AcqRel);
                    return Ok(());
                }
                Err(err) => {
                    last_err = Some(err);
                    if attempt + 1 < target.config.max_attempts {
                        std::thread::sleep(target.config.backoff_for_attempt(attempt));
                    }
                }
            }
        }
        Err(last_err.unwrap_or(PagerError::Closed))
    }
}

impl BucketBackend for PagerBucketBackend {
    fn head_object(&self, grant_id: u32, key: &str) -> Result<BucketObjectMeta, BucketError> {
        let meta = self
            .with_retry(|client| client.head_external(grant_id, key))
            .map_err(|err| map_pager_error(err, Some(key), None))?;
        Ok(BucketObjectMeta {
            key: key.to_owned(),
            size: meta.size,
            pin: external_pin_to_bucket(meta.pin),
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
        let effective_max = Some(max_keys.unwrap_or(self.default_list_max_keys).max(1));
        let page = self
            .with_retry(|client| {
                client.list_external(
                    grant_id,
                    prefix,
                    delimiter,
                    continuation_token,
                    effective_max,
                )
            })
            .map_err(|err| map_pager_error(err, Some(prefix), None))?;
        Ok(external_list_page_to_bucket(page))
    }

    fn resolve_range(
        &self,
        grant_id: u32,
        key: &str,
        pin: &BucketPin,
        offset: u64,
        len: u64,
    ) -> Result<ResolvedBucketRange, BucketError> {
        let ext_pin = bucket_pin_to_external(pin);
        let resolved = self
            .with_retry(|client| {
                client.resolve_external(grant_id, key, ext_pin.clone(), offset, len)
            })
            .map_err(|err| map_pager_error(err, Some(key), Some((offset, len))))?;
        Ok(resolved_range_to_bucket(resolved))
    }

    #[cfg(unix)]
    fn put_object_fd(
        &self,
        grant_id: u32,
        key: &str,
        file: &File,
        offset: u64,
        len: u64,
    ) -> Result<BucketPin, BucketError> {
        use std::os::fd::AsFd;
        let pin = self
            .with_retry(|client| client.put_external_fd(grant_id, key, file.as_fd(), offset, len))
            .map_err(|err| map_pager_error(err, Some(key), Some((offset, len))))?;
        Ok(external_pin_to_bucket(pin))
    }

    #[cfg(not(unix))]
    fn put_object_fd(
        &self,
        _grant_id: u32,
        _key: &str,
        _file: &File,
        _offset: u64,
        _len: u64,
    ) -> Result<BucketPin, BucketError> {
        Err(BucketError::Unsupported(
            "put_object_fd requires Unix SCM_RIGHTS".to_owned(),
        ))
    }

    fn delete_object(&self, grant_id: u32, key: &str) -> Result<(), BucketError> {
        self.with_retry(|client| client.delete_external(grant_id, key))
            .map_err(|err| map_pager_error(err, Some(key), None))
    }
}

pub(crate) fn is_disconnect_error(err: &PagerError) -> bool {
    if err.is_closed() {
        return true;
    }
    match err {
        PagerError::Io(io_err) | PagerError::Ring(RingError::Io(io_err)) => matches!(
            io_err.kind(),
            ErrorKind::BrokenPipe
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::UnexpectedEof
        ),
        _ => false,
    }
}

pub(crate) fn bucket_pin_to_external(pin: &BucketPin) -> ExternalPin {
    match pin {
        BucketPin::VersionId(v) => ExternalPin::VersionId(v.clone()),
        BucketPin::Etag(e) => ExternalPin::Etag(e.clone()),
    }
}

pub(crate) fn external_pin_to_bucket(pin: ExternalPin) -> BucketPin {
    match pin {
        ExternalPin::VersionId(v) => BucketPin::VersionId(v),
        ExternalPin::Etag(e) => BucketPin::Etag(e),
    }
}

pub(crate) fn external_list_page_to_bucket(page: ExternalListPage) -> BucketListPage {
    BucketListPage {
        entries: page
            .entries
            .into_iter()
            .map(|e| BucketListEntry {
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

pub(crate) fn resolved_range_to_bucket(range: ResolvedRange) -> ResolvedBucketRange {
    ResolvedBucketRange {
        file: range.file,
        present_offset: range.present_offset,
        present_len: range.present_len,
        total_len: range.total_len,
    }
}

pub(crate) fn map_pager_error(
    err: PagerError,
    key: Option<&str>,
    range: Option<(u64, u64)>,
) -> BucketError {
    match err {
        PagerError::NotFound(m) => BucketError::NotFound(m),
        PagerError::Unauthorized(m) => map_unauthorized(m),
        PagerError::ExternalContentChanged(m) => BucketError::ContentChanged {
            key: key.unwrap_or_default().to_owned(),
            expected_pin: m,
        },
        PagerError::InvalidRequest(m) => BucketError::InvalidArgument(m),
        PagerError::OutOfBounds { offset, len, total } => {
            BucketError::OutOfBounds { offset, len, total }
        }
        PagerError::Remote { code, message } => match code {
            ErrorCode::NotFound => BucketError::NotFound(message),
            ErrorCode::Unauthorized => map_unauthorized(message),
            ErrorCode::ExternalContentChanged => BucketError::ContentChanged {
                key: key.unwrap_or_default().to_owned(),
                expected_pin: message,
            },
            ErrorCode::InvalidRequest => BucketError::InvalidArgument(message),
            ErrorCode::OutOfBounds => {
                let (offset, len) = range.unwrap_or((0, 0));
                BucketError::OutOfBounds {
                    offset,
                    len,
                    total: 0,
                }
            }
            _ => BucketError::Io(format!("remote pager error ({code:?}): {message}")),
        },
        other => BucketError::Io(other.to_string()),
    }
}

fn map_unauthorized(message: String) -> BucketError {
    if message.contains("read-only") {
        BucketError::ReadOnly
    } else {
        BucketError::Unauthorized(message)
    }
}

#[cfg(test)]
#[path = "pager_test.rs"]
mod tests;
