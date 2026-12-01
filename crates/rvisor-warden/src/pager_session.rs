#![forbid(unsafe_code)]

//! Warden-side pager session wrapper providing:
//! - **P5 — Per-sandbox mapping / pin-set budget** ([`WardenPagerBudget`]): bounds
//!   simultaneously pinned blobs, resident pinned bytes, and cached open read-only
//!   cache file descriptors, evicting the least-recently-used unprotected pinned blobs
//!   via [`PagerClient::unpin_blob`] before violating the budget.
//! - **P4 — Transparent pager restart & pin-set re-declaration**
//!   ([`WardenPagerReconnectConfig`]): detects transport/disconnect failures on
//!   `rvisor-ring` IPC, flushes stale local cached FDs while retaining the active pin
//!   set, reconnects with bounded exponential backoff via
//!   [`PagerClient::reconnect_and_redeclare`], and seamlessly retries the interrupted
//!   operation so faulting guest vCPUs never observe a spurious `SIGBUS` or I/O error.
//!
//! # Lock Ordering
//! Whenever both locks are acquired, `client` is always acquired strictly before
//! `state`. Fast-path cache hits and introspection helpers (`held_pins`, `stats`,
//! `protect_blob`, `unprotect_blob`) lock only `state` and drop it before ever
//! touching `client`. `state` is never held across blocking pager IPC.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_blob::{BlobClass, BlobError, BlobId, BlobMeta, BlobStore};
use rvisor_protocol::JobId;
use rvisor_worker_pager::{
    ErrorCode, PagerBlobStore, PagerClient, PagerError, PrefetchRange, ResolvedRange,
};

/// Default maximum number of simultaneously pinned blobs per sandbox.
pub const DEFAULT_MAX_PINNED_BLOBS: usize = 256;

/// Default maximum resident bytes across all pinned blobs per sandbox (512 MiB).
pub const DEFAULT_MAX_RESIDENT_BYTES: u64 = 512 * 1024 * 1024;

/// Default maximum number of cached open read-only cache file descriptors per sandbox.
pub const DEFAULT_MAX_CACHED_FDS: usize = 256;

/// Default maximum reconnect attempts after a pager transport/disconnect failure.
pub const DEFAULT_MAX_RECONNECT_ATTEMPTS: u32 = 32;

/// Default initial backoff delay before retrying a failed pager reconnect.
pub const DEFAULT_INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_millis(5);

/// Default upper bound for exponential backoff between pager reconnect attempts.
pub const DEFAULT_MAX_RECONNECT_BACKOFF: Duration = Duration::from_millis(100);

/// Maximum number of times an interrupted IPC operation is re-attempted after
/// reconnecting to a restarted pager daemon.
const MAX_OP_RETRIES_AFTER_RECONNECT: u32 = 2;

/// Per-sandbox pin-set, resident-byte, and open-FD budget enforced by [`WardenPagerBlobStore`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WardenPagerBudget {
    /// Maximum number of simultaneously pinned blobs for this sandbox.
    pub max_pinned_blobs: usize,
    /// Maximum total tracked bytes across all pinned blobs for this sandbox.
    pub max_resident_bytes: u64,
    /// Maximum number of cached open read-only cache file descriptors.
    pub max_cached_fds: usize,
}

impl Default for WardenPagerBudget {
    fn default() -> Self {
        Self {
            max_pinned_blobs: DEFAULT_MAX_PINNED_BLOBS,
            max_resident_bytes: DEFAULT_MAX_RESIDENT_BYTES,
            max_cached_fds: DEFAULT_MAX_CACHED_FDS,
        }
    }
}

/// Bounded exponential-backoff retry policy for reconnecting to a restarted `PagerDaemon`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WardenPagerReconnectConfig {
    /// Maximum number of `reconnect_and_redeclare` attempts on transport failure.
    pub max_reconnect_attempts: u32,
    /// Initial backoff delay before retrying a failed reconnect attempt.
    pub initial_backoff: Duration,
    /// Maximum backoff delay between reconnect attempts.
    pub max_backoff: Duration,
}

impl Default for WardenPagerReconnectConfig {
    fn default() -> Self {
        Self {
            max_reconnect_attempts: DEFAULT_MAX_RECONNECT_ATTEMPTS,
            initial_backoff: DEFAULT_INITIAL_RECONNECT_BACKOFF,
            max_backoff: DEFAULT_MAX_RECONNECT_BACKOFF,
        }
    }
}

/// Runtime hit, IPC, budget-eviction, and reconnect counters for [`WardenPagerBlobStore`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct WardenPagerStats {
    /// Reads satisfied directly from a cached open FD + verified fetch-unit span (zero ring IPC).
    pub local_span_hits: u64,
    /// `ResolveBlob` IPC calls issued to the pager daemon.
    pub pager_resolves: u64,
    /// `PutMemfd` / `put_fd` uploads issued to the pager daemon.
    pub pager_puts: u64,
    /// `Prefetch` range hints forwarded to the pager daemon.
    pub prefetch_requests: u64,
    /// Total payload bytes returned by `get` / `get_range`.
    pub bytes_read: u64,
    /// Number of pinned blobs evicted via `unpin_blob` to stay within [`WardenPagerBudget`].
    pub budget_evictions: u64,
    /// Number of successful reconnects to a restarted pager daemon.
    pub reconnects: u64,
    /// Cumulative number of active pins re-declared across reconnects.
    pub pins_redeclared: u64,
    /// Current number of pinned blobs tracked for this sandbox.
    pub active_pinned_blobs: usize,
    /// Current tracked resident bytes across all active pinned blobs.
    pub active_resident_bytes: u64,
    /// Current number of cached open read-only cache file descriptors.
    pub active_cached_fds: usize,
}

#[derive(Copy, Clone, Debug)]
struct PinnedBlobEntry {
    total_len: u64,
    last_used_tick: u64,
    protected: bool,
}

#[derive(Debug)]
struct CachedFdEntry {
    file: File,
    file_identity: Option<(u64, u64)>,
    total_len: u64,
    /// Sorted, disjoint, coalesced verified byte intervals `[start, end)`.
    present_spans: Vec<(u64, u64)>,
    last_used_tick: u64,
}

impl CachedFdEntry {
    fn covers(&self, start: u64, end: u64) -> bool {
        if start == end {
            return start <= self.total_len;
        }
        for &(s, e) in &self.present_spans {
            if s <= start && end <= e {
                return true;
            }
            if s > start {
                break;
            }
        }
        false
    }

    fn merge_span(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        self.present_spans.push((start, end));
        self.present_spans.sort_unstable_by_key(|&(s, _)| s);
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(self.present_spans.len());
        for (s, e) in self.present_spans.drain(..) {
            if let Some(last) = merged.last_mut()
                && s <= last.1
            {
                last.1 = last.1.max(e);
            } else {
                merged.push((s, e));
            }
        }
        self.present_spans = merged;
    }
}

fn file_identity(file: &File) -> Option<(u64, u64)> {
    file.metadata().ok().map(|m| (m.dev(), m.ino()))
}

#[derive(Debug)]
struct SessionState {
    budget: WardenPagerBudget,
    tick: u64,
    pinned: HashMap<BlobId, PinnedBlobEntry>,
    protected_ids: HashSet<BlobId>,
    resident_bytes: u64,
    fd_cache: HashMap<BlobId, CachedFdEntry>,
}

impl SessionState {
    fn new(budget: WardenPagerBudget, initial_pins: &HashSet<BlobId>) -> Self {
        let mut state = Self {
            budget,
            tick: 0,
            pinned: HashMap::with_capacity(initial_pins.len()),
            protected_ids: HashSet::new(),
            resident_bytes: 0,
            fd_cache: HashMap::new(),
        };
        for &id in initial_pins {
            let tick = state.next_tick();
            state.pinned.insert(
                id,
                PinnedBlobEntry {
                    total_len: 0,
                    last_used_tick: tick,
                    protected: false,
                },
            );
        }
        state
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn touch_pin(&mut self, id: &BlobId, tick: u64) {
        if let Some(pin) = self.pinned.get_mut(id) {
            pin.last_used_tick = tick;
        }
    }

    fn try_read_cached(
        &mut self,
        id: &BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>, BlobError> {
        let end = offset
            .checked_add(len as u64)
            .ok_or(BlobError::OutOfBounds {
                offset,
                len: len as u64,
                total: u64::MAX,
            })?;
        let tick = self.next_tick();
        let Some(entry) = self.fd_cache.get_mut(id) else {
            return Ok(None);
        };
        if end > entry.total_len {
            return Err(BlobError::OutOfBounds {
                offset,
                len: len as u64,
                total: entry.total_len,
            });
        }
        if !entry.covers(offset, end) {
            return Ok(None);
        }
        entry.last_used_tick = tick;
        let buf = if len == 0 {
            Vec::new()
        } else {
            let mut buf = vec![0u8; len];
            entry.file.read_exact_at(&mut buf, offset)?;
            buf
        };
        self.touch_pin(id, tick);
        Ok(Some(buf))
    }

    fn cached_total_len(&mut self, id: &BlobId) -> Option<u64> {
        let tick = self.next_tick();
        let total = self.fd_cache.get_mut(id).map(|entry| {
            entry.last_used_tick = tick;
            entry.total_len
        });
        if total.is_some() {
            self.touch_pin(id, tick);
        }
        total
    }

    fn is_pinned(&self, id: &BlobId) -> bool {
        self.pinned.contains_key(id)
    }

    fn next_eviction_victim(&self, exclude: Option<BlobId>) -> Option<BlobId> {
        self.pinned
            .iter()
            .filter(|&(&id, entry)| !entry.protected && exclude != Some(id))
            .min_by_key(|(_, entry)| entry.last_used_tick)
            .map(|(&id, _)| id)
    }

    fn remove_pin_and_fd(&mut self, id: &BlobId) -> bool {
        self.fd_cache.remove(id);
        if let Some(removed) = self.pinned.remove(id) {
            self.resident_bytes = self.resident_bytes.saturating_sub(removed.total_len);
            true
        } else {
            false
        }
    }

    fn clear_fd_cache(&mut self) {
        self.fd_cache.clear();
    }

    fn record_pin(&mut self, id: BlobId, total_len: u64) {
        let tick = self.next_tick();
        let protected = self.protected_ids.contains(&id);
        if let Some(entry) = self.pinned.get_mut(&id) {
            if entry.total_len != total_len {
                self.resident_bytes = self
                    .resident_bytes
                    .saturating_sub(entry.total_len)
                    .saturating_add(total_len);
                entry.total_len = total_len;
            }
            entry.last_used_tick = tick;
            entry.protected = protected;
        } else {
            self.resident_bytes = self.resident_bytes.saturating_add(total_len);
            self.pinned.insert(
                id,
                PinnedBlobEntry {
                    total_len,
                    last_used_tick: tick,
                    protected,
                },
            );
        }
    }

    fn record_fd(
        &mut self,
        id: BlobId,
        file: File,
        total_len: u64,
        present_offset: u64,
        present_len: u64,
    ) {
        if self.budget.max_cached_fds == 0 {
            return;
        }
        let tick = self.next_tick();
        let new_ident = file_identity(&file);
        let span_end = present_offset.saturating_add(present_len).min(total_len);
        if let Some(entry) = self.fd_cache.get_mut(&id) {
            let same_inode = new_ident.is_some()
                && entry.file_identity == new_ident
                && entry.total_len == total_len;
            if !same_inode {
                entry.present_spans.clear();
            }
            entry.file = file;
            entry.file_identity = new_ident;
            entry.total_len = total_len;
            entry.merge_span(present_offset, span_end);
            entry.last_used_tick = tick;
            return;
        }
        while self.fd_cache.len() >= self.budget.max_cached_fds {
            let Some(evict_id) = self
                .fd_cache
                .iter()
                .min_by_key(|(_, e)| e.last_used_tick)
                .map(|(&k, _)| k)
            else {
                break;
            };
            self.fd_cache.remove(&evict_id);
        }
        let mut entry = CachedFdEntry {
            file,
            file_identity: new_ident,
            total_len,
            present_spans: Vec::new(),
            last_used_tick: tick,
        };
        entry.merge_span(present_offset, span_end);
        self.fd_cache.insert(id, entry);
    }

    fn protect(&mut self, id: BlobId) {
        self.protected_ids.insert(id);
        if let Some(entry) = self.pinned.get_mut(&id) {
            entry.protected = true;
        }
    }

    fn unprotect(&mut self, id: BlobId) {
        self.protected_ids.remove(&id);
        if let Some(entry) = self.pinned.get_mut(&id) {
            entry.protected = false;
        }
    }

    fn is_protected(&self, id: &BlobId) -> bool {
        self.protected_ids.contains(id)
    }
}

/// Thread-safe warden-side [`BlobStore`] backed by [`PagerClient`] with per-sandbox
/// pin-set/resident-byte budget enforcement (P5) and transparent pager-restart reconnect +
/// pin-set re-declaration (P4).
#[derive(Debug)]
pub struct WardenPagerBlobStore {
    client: Mutex<PagerClient>,
    state: Mutex<SessionState>,
    budget: WardenPagerBudget,
    reconnect: WardenPagerReconnectConfig,
    local_span_hits: AtomicU64,
    pager_resolves: AtomicU64,
    pager_puts: AtomicU64,
    prefetch_requests: AtomicU64,
    bytes_read: AtomicU64,
    budget_evictions: AtomicU64,
    reconnects: AtomicU64,
    pins_redeclared: AtomicU64,
}

impl WardenPagerBlobStore {
    /// Connect to a host `PagerDaemon` over its Unix socket and wrap the session with
    /// explicit [`WardenPagerBudget`] and [`WardenPagerReconnectConfig`].
    pub fn connect_unix(
        job_id: JobId,
        socket_path: impl AsRef<Path>,
        budget: WardenPagerBudget,
        reconnect: WardenPagerReconnectConfig,
    ) -> Result<Self, PagerError> {
        let client = PagerClient::connect_unix(job_id, socket_path)?;
        Ok(Self::new(client, budget, reconnect))
    }

    /// Wrap an already-connected [`PagerClient`] with explicit budget and reconnect policies.
    pub fn new(
        client: PagerClient,
        budget: WardenPagerBudget,
        reconnect: WardenPagerReconnectConfig,
    ) -> Self {
        let state = SessionState::new(budget, client.held_pins());
        Self {
            client: Mutex::new(client),
            state: Mutex::new(state),
            budget,
            reconnect,
            local_span_hits: AtomicU64::new(0),
            pager_resolves: AtomicU64::new(0),
            pager_puts: AtomicU64::new(0),
            prefetch_requests: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
            budget_evictions: AtomicU64::new(0),
            reconnects: AtomicU64::new(0),
            pins_redeclared: AtomicU64::new(0),
        }
    }

    /// Wrap an already-connected [`PagerClient`] with default budget and reconnect policies.
    pub fn with_default_config(client: PagerClient) -> Self {
        Self::new(
            client,
            WardenPagerBudget::default(),
            WardenPagerReconnectConfig::default(),
        )
    }

    /// Return the configured [`WardenPagerBudget`].
    pub const fn budget(&self) -> WardenPagerBudget {
        self.budget
    }

    /// Return the configured [`WardenPagerReconnectConfig`].
    pub const fn reconnect_config(&self) -> WardenPagerReconnectConfig {
        self.reconnect
    }

    /// Mark `blob_id` as protected from LRU budget eviction.
    ///
    /// May be called either before or after `blob_id` is first resolved.
    pub fn protect_blob(&self, blob_id: BlobId) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .protect(blob_id);
    }

    /// Clear LRU-eviction protection on `blob_id`.
    pub fn unprotect_blob(&self, blob_id: BlobId) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unprotect(blob_id);
    }

    /// Return whether `blob_id` is currently protected from LRU budget eviction.
    pub fn is_protected(&self, blob_id: &BlobId) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_protected(blob_id)
    }

    /// Return a snapshot of all [`BlobId`]s currently pinned by this sandbox.
    pub fn held_pins(&self) -> HashSet<BlobId> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pinned
            .keys()
            .copied()
            .collect()
    }

    /// Snapshot current hit, IPC, budget-eviction, and reconnect statistics.
    pub fn stats(&self) -> WardenPagerStats {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        WardenPagerStats {
            local_span_hits: self.local_span_hits.load(Ordering::Relaxed),
            pager_resolves: self.pager_resolves.load(Ordering::Relaxed),
            pager_puts: self.pager_puts.load(Ordering::Relaxed),
            prefetch_requests: self.prefetch_requests.load(Ordering::Relaxed),
            bytes_read: self.bytes_read.load(Ordering::Relaxed),
            budget_evictions: self.budget_evictions.load(Ordering::Relaxed),
            reconnects: self.reconnects.load(Ordering::Relaxed),
            pins_redeclared: self.pins_redeclared.load(Ordering::Relaxed),
            active_pinned_blobs: st.pinned.len(),
            active_resident_bytes: st.resident_bytes,
            active_cached_fds: st.fd_cache.len(),
        }
    }

    /// Number of successful reconnects to a restarted pager daemon.
    pub fn reconnect_count(&self) -> u64 {
        self.reconnects.load(Ordering::Acquire)
    }

    /// Forward asynchronous prefetch hints to the connected `PagerDaemon`, transparently
    /// reconnecting and re-declaring pins if the daemon restarted.
    pub fn prefetch(&self, targets: &[PrefetchRange]) -> Result<(), PagerError> {
        if targets.is_empty() {
            return Ok(());
        }
        self.prefetch_requests
            .fetch_add(targets.len() as u64, Ordering::Relaxed);
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        self.call_with_reconnect_locked(&mut client, |c| c.prefetch(targets))
    }

    /// Forward an opaque `RVVM` volume RPC frame through the pager daemon's volume relay.
    ///
    /// Acquires only `self.client` (preserving `client -> state` lock order) and returns
    /// `(reply, reconnect_gen)` where `reconnect_gen` is the reconnect count observed under
    /// `self.client` when the frame was sent. Never resends a `VolumeRelay` frame on transport
    /// error: reconnects the pager session for subsequent blob reads and returns
    /// [`PagerError::Closed`] so `VolumeSession` reopens and replays with its original `seq`.
    pub fn volume_relay_call(
        &self,
        volume_id: u64,
        seq: u64,
        payload: &[u8],
    ) -> Result<(Vec<u8>, u64), PagerError> {
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let reconnect_gen = self.reconnects.load(Ordering::Acquire);
        match client.volume_relay_call(volume_id, seq, payload) {
            Ok(reply) => Ok((reply, reconnect_gen)),
            Err(err) if is_transport_error(&err) => {
                // Never resend a VolumeRelay frame: OpenSession/PollRecalls are not idempotent.
                if self.reconnect.max_reconnect_attempts > 0 {
                    let _ = self.reconnect_and_redeclare_locked(&mut client);
                }
                Err(PagerError::Closed)
            }
            Err(err) => Err(err),
        }
    }

    /// Upload a `BlobClass::Data` payload through the connected `PagerDaemon` and return its
    /// content-addressed [`BlobId`] and [`BlobMeta`].
    pub fn put_data_blob(&self, data: &[u8]) -> Result<(BlobId, BlobMeta), PagerError> {
        let mut temp_file = create_unlinked_upload_file()?;
        if !data.is_empty() {
            temp_file.write_all(data)?;
        }
        self.pager_puts.fetch_add(1, Ordering::Relaxed);
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        self.call_with_reconnect_locked(&mut client, |c| {
            c.put_fd(BlobClass::Data, temp_file.as_fd(), 0, data.len() as u64)
        })
    }

    /// Unpin `blob_id` at the pager daemon and evict any locally cached open FD for it.
    pub fn unpin_blob(&self, blob_id: BlobId) -> Result<(), PagerError> {
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fd_cache
            .remove(&blob_id);
        self.call_with_reconnect_locked(&mut client, |c| c.unpin_blob(blob_id))?;
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove_pin_and_fd(&blob_id);
        Ok(())
    }

    /// Explicitly reconnect to the pager daemon, flush stale local FDs, and re-declare all
    /// active pins. Returns the number of pins re-declared.
    pub fn reconnect_and_redeclare(&self) -> Result<usize, PagerError> {
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        self.reconnect_and_redeclare_locked(&mut client)
    }

    /// Force an immediate reconnect and pin-set re-declaration (alias for
    /// [`Self::reconnect_and_redeclare`] useful for proactive reconnects and tests).
    pub fn force_reconnect_and_redeclare(&self) -> Result<usize, PagerError> {
        self.reconnect_and_redeclare()
    }

    /// Flush stale local cached FDs and reconnect + re-declare pins with bounded exponential
    /// backoff. Caller MUST hold `self.client` and MUST NOT hold `self.state`.
    fn reconnect_and_redeclare_locked(
        &self,
        client: &mut PagerClient,
    ) -> Result<usize, PagerError> {
        // Always flush stale local FDs so subsequent reads re-verify against the restarted daemon,
        // while keeping `state.pinned` and `client.held_pins()` intact for re-declaration.
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear_fd_cache();

        if self.reconnect.max_reconnect_attempts == 0 {
            return Err(PagerError::Closed);
        }

        let mut backoff = self.reconnect.initial_backoff;
        let max_backoff = self.reconnect.max_backoff.max(backoff);
        let mut last_err = PagerError::Closed;

        for attempt in 0..self.reconnect.max_reconnect_attempts {
            match client.reconnect_and_redeclare() {
                Ok(()) => {
                    let redeclared = client.held_pins().len();
                    self.reconnects.fetch_add(1, Ordering::Release);
                    self.pins_redeclared
                        .fetch_add(redeclared as u64, Ordering::Relaxed);
                    return Ok(redeclared);
                }
                Err(err) => {
                    let retryable = is_transport_error(&err);
                    last_err = err;
                    if !retryable || attempt + 1 >= self.reconnect.max_reconnect_attempts {
                        break;
                    }
                    if !backoff.is_zero() {
                        thread::sleep(backoff);
                    }
                    backoff = backoff.saturating_mul(2).min(max_backoff);
                }
            }
        }

        Err(last_err)
    }

    /// Execute a `PagerClient` operation, transparently reconnecting and retrying on
    /// transport/disconnect errors. Caller MUST hold `self.client` and MUST NOT hold `self.state`.
    fn call_with_reconnect_locked<T, F>(
        &self,
        client: &mut PagerClient,
        mut op: F,
    ) -> Result<T, PagerError>
    where
        F: FnMut(&mut PagerClient) -> Result<T, PagerError>,
    {
        let mut retries_left = MAX_OP_RETRIES_AFTER_RECONNECT;
        loop {
            match op(client) {
                Ok(val) => return Ok(val),
                Err(err)
                    if is_transport_error(&err)
                        && self.reconnect.max_reconnect_attempts > 0
                        && retries_left > 0 =>
                {
                    retries_left -= 1;
                    self.reconnect_and_redeclare_locked(client)?;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Evict oldest unprotected pinned blob(s) until `pinned.len() < max_pinned_blobs` (when
    /// reserving a new slot) and `resident_bytes + additional_bytes <= max_resident_bytes`.
    ///
    /// Caller MUST hold `self.client` and MUST NOT hold `self.state`.
    fn make_budget_room_locked(
        &self,
        client: &mut PagerClient,
        target_id: BlobId,
        additional_slots: usize,
        additional_bytes: u64,
    ) -> Result<(), BlobError> {
        if self.budget.max_pinned_blobs == 0 && additional_slots > 0 {
            return Err(quota_exceeded("pager pin-set budget max_pinned_blobs is 0"));
        }
        if additional_bytes > self.budget.max_resident_bytes {
            return Err(quota_exceeded(format!(
                "blob requires {additional_bytes} bytes, exceeding max_resident_bytes ({})",
                self.budget.max_resident_bytes
            )));
        }

        loop {
            let victim = {
                let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let slots_ok = st.pinned.len().saturating_add(additional_slots)
                    <= self.budget.max_pinned_blobs;
                let bytes_ok = st.resident_bytes.saturating_add(additional_bytes)
                    <= self.budget.max_resident_bytes;
                if slots_ok && bytes_ok {
                    return Ok(());
                }
                match st.next_eviction_victim(Some(target_id)) {
                    Some(v) => v,
                    None => {
                        return Err(quota_exceeded(format!(
                            "pager pin-set budget exhausted ({}/{} pinned, {}/{} bytes) with no unprotected eviction victims",
                            st.pinned.len(),
                            self.budget.max_pinned_blobs,
                            st.resident_bytes,
                            self.budget.max_resident_bytes
                        )));
                    }
                }
            };

            // Release `state` before blocking unpin IPC (strict `client -> state` lock order).
            self.call_with_reconnect_locked(client, |c| c.unpin_blob(victim))
                .map_err(|e| pager_err_to_blob_err(e, victim, None))?;
            let removed = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove_pin_and_fd(&victim);
            if removed {
                self.budget_evictions.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn resolve_via_ipc(
        &self,
        id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<(File, u64, u64, u64), BlobError> {
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());

        let already_pinned = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_pinned(&id);

        if !already_pinned {
            let min_needed = offset.saturating_add(len);
            self.make_budget_room_locked(&mut client, id, 1, min_needed)?;
        }

        self.pager_resolves.fetch_add(1, Ordering::Relaxed);
        let resolved: ResolvedRange = self
            .call_with_reconnect_locked(&mut client, |c| c.resolve_blob(id, offset, len))
            .map_err(|e| pager_err_to_blob_err(e, id, Some((offset, len))))?;

        let total_len = resolved.total_len;
        let present_offset = resolved.present_offset;
        let present_len = resolved.present_len;
        let file = resolved.file;

        // Now that the exact `total_len` is known, verify the post-resolve resident byte budget.
        let extra_bytes = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let prev = st.pinned.get(&id).map_or(0, |e| e.total_len);
            total_len.saturating_sub(prev)
        };
        if extra_bytes > 0
            && let Err(err) = self.make_budget_room_locked(&mut client, id, 0, extra_bytes)
        {
            if !already_pinned {
                // Roll back the over-budget pin at the daemon so we never violate the budget.
                let _ = self.call_with_reconnect_locked(&mut client, |c| c.unpin_blob(id));
            }
            return Err(err);
        }

        let dup_for_cache = file.try_clone()?;
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.record_pin(id, total_len);
            st.record_fd(id, dup_for_cache, total_len, present_offset, present_len);
        }

        Ok((file, present_offset, present_len, total_len))
    }
}

impl BlobStore for WardenPagerBlobStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let _alg = id.tag.algorithm()?;
        let mut temp_file = create_unlinked_upload_file()?;
        if !data.is_empty() {
            temp_file.write_all(data)?;
        }
        self.pager_puts.fetch_add(1, Ordering::Relaxed);
        let (uploaded_id, meta) = {
            let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
            self.call_with_reconnect_locked(&mut client, |c| {
                c.put_fd(id.tag.class(), temp_file.as_fd(), 0, data.len() as u64)
            })
            .map_err(|e| pager_err_to_blob_err(e, *id, None))?
        };
        if uploaded_id != *id {
            return Err(BlobError::BlobIdMismatch {
                expected: *id,
                actual: uploaded_id,
            });
        }
        Ok(meta)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        let _alg = id.tag.algorithm()?;
        let cached_len = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cached_total_len(id);
        if let Some(total) = cached_len {
            let len_usize = usize::try_from(total).map_err(|_| {
                BlobError::InvalidFormat(format!("blob size {total} overflows usize"))
            })?;
            return self.get_range(id, 0, len_usize);
        }

        let (file, present_offset, present_len, total_len) = self.resolve_via_ipc(*id, 0, 0)?;
        let total_usize = usize::try_from(total_len).map_err(|_| {
            BlobError::InvalidFormat(format!("blob size {total_len} overflows usize"))
        })?;
        if total_usize == 0 {
            return Ok(Vec::new());
        }

        let mut buf = vec![0u8; total_usize];
        let first_end = present_offset.saturating_add(present_len).min(total_len);
        if present_offset == 0 && first_end > 0 {
            let first_usize = first_end as usize;
            file.read_exact_at(&mut buf[..first_usize], 0)?;
            if first_end < total_len {
                let tail_len = total_len - first_end;
                let (tail_file, tail_off, tail_present_len, tail_total) =
                    self.resolve_via_ipc(*id, first_end, tail_len)?;
                if tail_total != total_len {
                    return Err(BlobError::InvalidFormat(format!(
                        "pager blob total_len changed mid-read: {total_len} -> {tail_total}"
                    )));
                }
                validate_present_span(first_end, tail_len, tail_off, tail_present_len, tail_total)?;
                tail_file.read_exact_at(&mut buf[first_usize..], first_end)?;
            }
        } else {
            let (full_file, full_off, full_present_len, full_total) =
                self.resolve_via_ipc(*id, 0, total_len)?;
            if full_total != total_len {
                return Err(BlobError::InvalidFormat(format!(
                    "pager blob total_len changed mid-read: {total_len} -> {full_total}"
                )));
            }
            validate_present_span(0, total_len, full_off, full_present_len, full_total)?;
            full_file.read_exact_at(&mut buf, 0)?;
        }

        self.bytes_read
            .fetch_add(buf.len() as u64, Ordering::Relaxed);
        Ok(buf)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        let _alg = id.tag.algorithm()?;
        if let Some(bytes) = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_read_cached(id, offset, len)?
        {
            self.local_span_hits.fetch_add(1, Ordering::Relaxed);
            self.bytes_read
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            return Ok(bytes);
        }

        let (file, present_offset, present_len, total_len) =
            self.resolve_via_ipc(*id, offset, len as u64)?;
        validate_present_span(offset, len as u64, present_offset, present_len, total_len)?;
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; len];
        file.read_exact_at(&mut buf, offset)?;
        self.bytes_read
            .fetch_add(buf.len() as u64, Ordering::Relaxed);
        Ok(buf)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        let _alg = id.tag.algorithm()?;
        if let Some(total) = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cached_total_len(id)
        {
            self.local_span_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(Some(BlobMeta {
                size: total,
                last_written_unix_ms: 0,
                version_id: None,
            }));
        }
        match self.resolve_via_ipc(*id, 0, 0) {
            Ok((_, _, _, total_len)) => Ok(Some(BlobMeta {
                size: total_len,
                last_written_unix_ms: 0,
                version_id: None,
            })),
            Err(BlobError::NotFound(_)) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn delete(&self, _id: &BlobId, _expected_version: Option<&str>) -> Result<bool, BlobError> {
        Err(BlobError::Unauthorized(
            "WardenPagerBlobStore does not allow deleting blobs from a sandbox client".into(),
        ))
    }

    fn list(&self, _class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        Err(BlobError::Unauthorized(
            "WardenPagerBlobStore does not allow listing blobs from a sandbox client".into(),
        ))
    }
}

impl PagerBlobStore for WardenPagerBlobStore {}

/// Returns `true` when `err` indicates a disconnected, reset, timed-out, or closed IPC transport
/// that should trigger reconnect + pin-set re-declaration.
fn is_transport_error(err: &PagerError) -> bool {
    err.is_closed()
        || matches!(
            err,
            PagerError::Closed | PagerError::Io(_) | PagerError::Ring(_)
        )
}

fn quota_exceeded(msg: impl Into<String>) -> BlobError {
    BlobError::Io(io::Error::new(io::ErrorKind::QuotaExceeded, msg.into()))
}

fn create_unlinked_upload_file() -> io::Result<File> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let base = std::env::temp_dir();
    for _ in 0..16 {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!("rvisor-warden-put-{pid}-{n}.tmp"));
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                let _ = fs::remove_file(&path);
                return Ok(file);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique temporary upload file",
    ))
}

fn validate_present_span(
    req_offset: u64,
    req_len: u64,
    present_offset: u64,
    present_len: u64,
    total_len: u64,
) -> Result<(u64, u64), BlobError> {
    let req_end = req_offset
        .checked_add(req_len)
        .ok_or(BlobError::OutOfBounds {
            offset: req_offset,
            len: req_len,
            total: total_len,
        })?;
    if req_end > total_len {
        return Err(BlobError::OutOfBounds {
            offset: req_offset,
            len: req_len,
            total: total_len,
        });
    }
    let present_end = present_offset.saturating_add(present_len).min(total_len);
    if req_len > 0 && (present_offset > req_offset || present_end < req_end) {
        return Err(BlobError::InvalidFormat(format!(
            "pager resolved span [{present_offset}, {present_end}) does not cover requested range [{req_offset}, {req_end}) (total_len={total_len})"
        )));
    }
    Ok((req_end, present_end))
}

fn pager_err_to_blob_err(err: PagerError, id: BlobId, range: Option<(u64, u64)>) -> BlobError {
    let (offset, len) = range.unwrap_or((0, 0));
    match err {
        PagerError::Blob(b) => b,
        PagerError::Io(e) => BlobError::Io(e),
        PagerError::NotFound(_) => BlobError::NotFound(id),
        PagerError::Unauthorized(msg) => BlobError::Unauthorized(msg),
        PagerError::QuotaExceeded(msg) => {
            BlobError::Io(io::Error::new(io::ErrorKind::QuotaExceeded, msg))
        }
        PagerError::OutOfBounds { offset, len, total } => {
            BlobError::OutOfBounds { offset, len, total }
        }
        PagerError::VerificationFailed(msg)
        | PagerError::InvalidRequest(msg)
        | PagerError::Protocol(msg) => BlobError::InvalidFormat(msg),
        PagerError::Remote { code, message } => match code {
            ErrorCode::NotFound => BlobError::NotFound(id),
            ErrorCode::Unauthorized => BlobError::Unauthorized(message),
            ErrorCode::OutOfBounds => BlobError::OutOfBounds {
                offset,
                len,
                total: 0,
            },
            ErrorCode::VerificationFailed | ErrorCode::InvalidRequest => {
                BlobError::InvalidFormat(message)
            }
            _ => BlobError::Io(io::Error::other(message)),
        },
        other => BlobError::Io(io::Error::other(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_blob::{BlobTag, HashAlgorithm};

    fn dummy_blob_id(seed: u8) -> BlobId {
        BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
            [seed; 32],
        )
    }

    #[test]
    fn budget_and_reconnect_defaults_are_sane() {
        let budget = WardenPagerBudget::default();
        assert_eq!(budget.max_pinned_blobs, DEFAULT_MAX_PINNED_BLOBS);
        assert_eq!(budget.max_resident_bytes, DEFAULT_MAX_RESIDENT_BYTES);
        assert_eq!(budget.max_cached_fds, DEFAULT_MAX_CACHED_FDS);

        let reconnect = WardenPagerReconnectConfig::default();
        assert!(reconnect.max_reconnect_attempts > 0);
        assert!(reconnect.initial_backoff <= reconnect.max_backoff);
    }

    #[test]
    fn session_state_lru_skips_protected_and_updates_on_touch() {
        let mut st = SessionState::new(WardenPagerBudget::default(), &HashSet::new());
        let a = dummy_blob_id(1);
        let b = dummy_blob_id(2);
        let c = dummy_blob_id(3);

        st.protect(a);
        st.record_pin(a, 4096);
        st.record_pin(b, 4096);
        st.record_pin(c, 4096);

        // `a` is oldest, but protected -> `b` should be selected first.
        assert_eq!(st.next_eviction_victim(None), Some(b));

        // Touch `b` -> now `c` is oldest unprotected.
        let tick = st.next_tick();
        st.touch_pin(&b, tick);
        assert_eq!(st.next_eviction_victim(None), Some(c));

        // Protect `b` and `c` as well -> no victim remains.
        st.protect(b);
        st.protect(c);
        assert_eq!(st.next_eviction_victim(None), None);

        // Unprotect `a` -> `a` becomes eligible again.
        st.unprotect(a);
        assert_eq!(st.next_eviction_victim(None), Some(a));
    }

    #[test]
    fn session_state_tracks_resident_bytes_across_updates_and_removals() {
        let mut st = SessionState::new(WardenPagerBudget::default(), &HashSet::new());
        let a = dummy_blob_id(10);
        let b = dummy_blob_id(11);

        st.record_pin(a, 8192);
        st.record_pin(b, 4096);
        assert_eq!(st.resident_bytes, 12_288);

        // Updating `a`'s size adjusts resident_bytes cleanly.
        st.record_pin(a, 16_384);
        assert_eq!(st.resident_bytes, 20_480);

        assert!(st.remove_pin_and_fd(&a));
        assert_eq!(st.resident_bytes, 4096);
        assert!(!st.remove_pin_and_fd(&a));
        assert_eq!(st.resident_bytes, 4096);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn volume_relay_call_reconnects_without_resending_on_transport_error() {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        use rvisor_blob::LocalDirStore;
        use rvisor_protocol::{PlacementEpoch, TenantId};
        use rvisor_worker_pager::{
            PagerConfig, PagerDaemon, SandboxRegistration, VolumeRelayBackend,
        };

        struct CountingRelay {
            calls: Arc<AtomicUsize>,
        }

        impl VolumeRelayBackend for CountingRelay {
            fn forward(
                &self,
                _job_id: JobId,
                _tenant_id: TenantId,
                _epoch: PlacementEpoch,
                _volume_id: u64,
                _seq: u64,
                payload: &[u8],
            ) -> Result<Vec<u8>, PagerError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(payload.to_vec())
            }
        }

        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-warden-ps-relay-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _dir_guard = TempDirGuard(dir.clone());
        let blob_dir = dir.join("blobs");
        let cache_dir = dir.join("cache");
        let sock = dir.join("pager.sock");
        fs::create_dir_all(&blob_dir).unwrap();
        let backing = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
        let job = JobId::new(1, 9001);
        let vol_id = 77;

        let calls1 = Arc::new(AtomicUsize::new(0));
        let daemon1 = PagerDaemon::new(
            PagerConfig::new(&cache_dir),
            Arc::clone(&backing) as Arc<dyn PagerBlobStore>,
        )
        .unwrap()
        .with_volume_relay(Arc::new(CountingRelay {
            calls: Arc::clone(&calls1),
        }));
        daemon1
            .register_sandbox(
                SandboxRegistration::new(job, 1, PlacementEpoch(1))
                    .with_volume_allowlist(vec![vol_id]),
            )
            .unwrap();
        daemon1.bind_unix(&sock).unwrap();

        let store = WardenPagerBlobStore::connect_unix(
            job,
            &sock,
            WardenPagerBudget::default(),
            WardenPagerReconnectConfig {
                max_reconnect_attempts: 20,
                initial_backoff: Duration::from_millis(5),
                max_backoff: Duration::from_millis(20),
            },
        )
        .unwrap();

        let (ok1, gen1) = store.volume_relay_call(vol_id, 1, b"first").unwrap();
        assert_eq!(ok1, b"first");
        assert_eq!(gen1, 0);
        assert_eq!(calls1.load(Ordering::SeqCst), 1);
        assert_eq!(store.reconnect_count(), 0);

        // Restart the pager daemon on the same socket.
        daemon1.shutdown();
        drop(daemon1);

        let calls2 = Arc::new(AtomicUsize::new(0));
        let daemon2 = PagerDaemon::new(
            PagerConfig::new(&cache_dir),
            Arc::clone(&backing) as Arc<dyn PagerBlobStore>,
        )
        .unwrap()
        .with_volume_relay(Arc::new(CountingRelay {
            calls: Arc::clone(&calls2),
        }));
        daemon2
            .register_sandbox(
                SandboxRegistration::new(job, 1, PlacementEpoch(1))
                    .with_volume_allowlist(vec![vol_id]),
            )
            .unwrap();
        daemon2.bind_unix(&sock).unwrap();

        // Transport error must reconnect without resending the frame to daemon2.
        let err = store
            .volume_relay_call(vol_id, 2, b"non-idempotent")
            .unwrap_err();
        assert!(
            matches!(err, PagerError::Closed),
            "expected PagerError::Closed, got {err:?}"
        );
        assert_eq!(store.reconnect_count(), 1);
        assert_eq!(
            calls2.load(Ordering::SeqCst),
            0,
            "volume_relay_call must not resend frame after reconnect"
        );

        // Subsequent call uses the reconnected session cleanly.
        let (ok2, gen2) = store.volume_relay_call(vol_id, 3, b"reopen").unwrap();
        assert_eq!(ok2, b"reopen");
        assert_eq!(gen2, 1);
        assert_eq!(calls2.load(Ordering::SeqCst), 1);

        drop(store);
        daemon2.shutdown();
    }
}
