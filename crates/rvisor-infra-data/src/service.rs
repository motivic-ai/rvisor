//! Core [`DataService`] engine tying together catalog, sessions, all 7 data primitives,
//! `rvisor-blob` spilling, group-commit WAL replay, Raft regional replication, and cross-region
//! CRDT sync / global home-region forwarding.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{
    Arc, Condvar, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, TryLockError, Weak,
};
use std::time::{Duration, Instant};

use rustls::ClientConfig;
use rustls_pki_types::ServerName;
use rvisor_blob::{BlobId, BlobStore, MemoryStore};
use rvisor_infra_log::raft::{NodeId, RaftNode, ReplicatedLog};
use rvisor_infra_svid::{DataGrantError, DataGrantVerifier};
use rvisor_protocol::{DataGrant, JobId, LeaderTerm};

use crate::auth::{
    Caller, FenceCell, GrantRule, JobGrant, authorize, authorize_blob_roots, authorize_reserved,
    authorize_reserved_write, authorize_sync, can_read_reserved, grant_rule, is_reserved_namespace,
};
use crate::catalog::{
    BlobSpiller, DEFAULT_BLOB_SPILL_THRESHOLD, DEFAULT_EPHEMERAL_TTL_MS, JobFence, ObjectMeta,
    ParsedWalValue, SessionTable, StoredValue, parse_session_holder_id,
};
use crate::counter::{CounterCasPreview, CounterObject, FrozenCounter};
use crate::dict::{
    DEFAULT_DICT_SCAN_INDEX_IDLE_MS, DictCasPreview, DictObject, DictScanIndexStats, FrozenDict,
    PreparedDictTxWrite,
};
use crate::error::DataError;
use crate::future::{FrozenFuture, FutureObject, FutureSubscribePlan};
use crate::lock::{FrozenLock, LockObject};
use crate::log::{DataLog, LocalWalDataLog, UnresolvedSync};
use crate::proto::{
    BinReader, BinWriter, Consistency, CounterDeltaSlot, CreateOrOpenReq, CreateOrOpenResp,
    DATA_PROTO_VERSION, DictDeltaEntry, FLAG_CANCEL, FLAG_DURABLE, FLAG_GRANT, FLAG_STALE_OK,
    FrameHeader, LockMode, MAX_BLOB_ROOTS_PAGE, MAX_DATA_FRAME_LEN, MAX_OBJECT_SCAN_EXAMINED,
    MAX_OBJECT_SCAN_LIMIT, MAX_SINGLE_ITEM_PAYLOAD_LEN, OBJ_FLAG_SINGLE_READER, ObjectKind, Opcode,
    negotiate_data_version,
};
use crate::queue::{FrozenQueue, QueueObject};
use crate::raft_log::{DataRaftStateMachine, RaftDataLog, Stopped};
use crate::replication::{
    DEFAULT_BLACKOUT_FAILURE_THRESHOLD, RegionHealth, RemoteRegionPool, is_connectivity_error,
};
use crate::ring::{AsyncRingWaiter, FrozenRing, MAX_LONG_POLL_WAIT_MS, RingObject};
use crate::util::{
    Clock, FastBuildHasher, SystemClock, crc32c, generate_capability_token, generate_server_id,
};

const DATA_SNAPSHOT_MAGIC: [u8; 4] = *b"RVDS";
/// v3 adds `total_expired` to the queue snapshot header and `expire_at_ms` to each queue entry.
/// Older versions are refused.
const DATA_SNAPSHOT_VERSION: u16 = 4;
/// Dedicated non-colliding ID space for unlogged local handles of remote `Consistency::Global`
/// objects homed in another region. Local/logged object IDs occupy `1..REMOTE_ALIAS_ID_BASE`,
/// while remote-global alias handles occupy `REMOTE_ALIAS_ID_BASE..u64::MAX` and are allocated
/// monotonically for the lifetime of the `DataService` without ever resetting on snapshot restore.
pub(crate) const REMOTE_ALIAS_ID_BASE: u64 = 1u64 << 63;

// WAL command record discriminants
const WAL_CMD_CREATE_OBJECT: u8 = 1;
const WAL_CMD_DELETE_OBJECT: u8 = 2;
const WAL_CMD_RING_APPEND: u8 = 3;
// 4: retired WAL_CMD_QUEUE_PUT (pre-max-wait layout); unknown command on replay.
const WAL_CMD_QUEUE_ACK_SEQS: u8 = 5;
const WAL_CMD_DICT_PUT: u8 = 6;
const WAL_CMD_DICT_DELETE: u8 = 7;
const WAL_CMD_DICT_CLEAR: u8 = 8;
const WAL_CMD_DICT_MERGE_DELTA: u8 = 9;
const WAL_CMD_DICT_TX: u8 = 10;
const WAL_CMD_COUNTER_SET: u8 = 11;
const WAL_CMD_COUNTER_ADD: u8 = 12;
const WAL_CMD_COUNTER_MERGE_DELTA: u8 = 13;
const WAL_CMD_LOCK_GRANT: u8 = 14;
const WAL_CMD_LOCK_RENEW: u8 = 15;
const WAL_CMD_LOCK_RELEASE: u8 = 16;
const WAL_CMD_FUTURE_RESOLVE: u8 = 17;
const WAL_CMD_FUTURE_SUBSCRIBE: u8 = 18;
const WAL_CMD_FUTURE_ACK: u8 = 19;
const WAL_CMD_RING_APPEND_INLINE: u8 = 20;
thread_local! {
    static JOB_CALLER: std::cell::Cell<Option<(JobId, JobFence, u64)>> = const { std::cell::Cell::new(None) };
    /// Replicated term synchronized at mutation admission (zero outside that request).
    static ADMITTED_TERM: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// This object operation was forwarded to its home region.
    static FORWARDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The successful answer was read from this member's catalog.
    static OBSERVED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The request may have had an effect that this member did not log.
    static UNLOGGED_EFFECT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether the request running on this thread is already backed by the log: it handed an
    /// entry to `DataLog::append`, or confirmed leadership itself.
    static CONFIRMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether the request submitted a log entry that succeeded or ended with an unknown outcome.
    static PROPOSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether the handler already checked member stop state at its own commit/delivery point.
    static COMPLETION_CHECKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// When the by-name read on this thread was dispatched: its wait for a publisher keeps to
    /// one proposal timeout from here, the read's barrier included.
    static READ_STARTED: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// Check at the object mutation, after acquiring the primitive or waking from its wait.
#[derive(Clone, Copy, Default)]
pub(crate) struct MutationCheck<'a>(Option<(&'a DataService, &'a JobGrant)>);

impl MutationCheck<'_> {
    #[inline]
    pub(crate) fn locked<G>(&self, mut acquire: impl FnMut() -> G) -> Result<G, DataError> {
        let mut guard = acquire();
        if let Some((service, grant)) = self.0 {
            loop {
                service.check_expiry(grant.grant().job_id, grant.grant().not_after_unix_ms)?;
                if grant.fence_moves().is_none() {
                    break;
                }
                // Recovery takes the fence view before object locks. Drop the object before
                // consulting it, then acquire and validate the object again.
                drop(guard);
                service.check_grant_fence(grant)?;
                guard = acquire();
            }
        }
        Ok(guard)
    }
}

struct JobCallerGuard(Option<(JobId, JobFence, u64)>);

impl JobCallerGuard {
    fn enter(caller: Caller<'_>) -> Self {
        Self(JOB_CALLER.replace(match caller {
            Caller::Job(grant) => Some((
                grant.grant().job_id,
                grant.fence(),
                grant.grant().not_after_unix_ms,
            )),
            _ => None,
        }))
    }
}

impl Drop for JobCallerGuard {
    fn drop(&mut self) {
        JOB_CALLER.set(self.0);
    }
}

struct SessionCloseGuard<'a> {
    pending: &'a AtomicUsize,
    _read: RwLockReadGuard<'a, ()>,
}

impl Drop for SessionCloseGuard<'_> {
    fn drop(&mut self) {
        self.pending.fetch_sub(1, Ordering::Release);
    }
}

struct DispatchFrame;

impl DispatchFrame {
    fn enter() -> Self {
        Self::reset();
        Self
    }

    fn reset() {
        ADMITTED_TERM.set(0);
        CONFIRMED.set(false);
        PROPOSED.set(false);
        COMPLETION_CHECKED.set(false);
        OBSERVED.set(false);
        FORWARDED.set(false);
        UNLOGGED_EFFECT.set(false);
        READ_STARTED.set(None);
    }
}

impl Drop for DispatchFrame {
    fn drop(&mut self) {
        Self::reset();
    }
}

/// Pins this thread's replicated writes to `term` until dropped, for work that does not come
/// through dispatch.
struct AdmittedTerm(u64);

impl AdmittedTerm {
    fn enter(term: u64) -> Self {
        Self(ADMITTED_TERM.replace(term))
    }
}

impl Drop for AdmittedTerm {
    fn drop(&mut self) {
        ADMITTED_TERM.set(self.0);
    }
}

// Local WAL persists fenced opens and their closes so placement epochs and session
// membership survive restart. Raft persists every session command.
const WAL_CMD_SESSION_OPEN: u8 = 21;
const WAL_CMD_SESSION_HEARTBEAT: u8 = 22;
const WAL_CMD_SESSION_CLOSE: u8 = 23;
const WAL_CMD_SESSION_OPEN_FENCED: u8 = 24;
const WAL_CMD_QUEUE_PUT_V2: u8 = 25;
const WAL_CMD_QUEUE_EXPIRE_SEQS: u8 = 26;
const WAL_CMD_QUEUE_WITH_EXPIRY: u8 = 27;
/// A job's fence raised by a presented grant; persisted in both modes, as the fenced open is.
const WAL_CMD_FENCE_RAISE: u8 = 28;
const WAL_CMD_SESSION_ID_FLOOR: u8 = 29;

/// Number of session IDs reserved per `WAL_CMD_SESSION_ID_FLOOR` record on a local WAL.
const LOCAL_SESSION_ID_FLOOR_STRIDE: u64 = 1 << 20;

/// Leave excess expirations for a later flush when the primary command nearly fills a record.
fn piggyback_expiry_limit(primary_len: usize) -> usize {
    let limit = crate::log::MAX_WAL_RECORD_PAYLOAD.min(rvisor_infra_log::raft::MAX_PROPOSAL_BYTES);
    (limit.saturating_sub(primary_len).saturating_sub(5) / 8).min(MAX_QUEUE_EXPIRE_WAL_BATCH)
}

/// One log index covers both the queue mutation and the expirations it claimed.
fn queue_wal_with_expiry(primary: Vec<u8>, expired: &[u64]) -> Vec<u8> {
    if expired.is_empty() {
        return primary;
    }
    let mut w = BinWriter::with_capacity(5 + expired.len() * 8 + primary.len());
    w.write_u8(WAL_CMD_QUEUE_WITH_EXPIRY);
    w.write_u32(expired.len() as u32);
    for &seq in expired {
        w.write_u64(seq);
    }
    w.write_raw(&primary);
    w.into_vec()
}

/// Maximum expired sequence numbers written in a single `WAL_CMD_QUEUE_EXPIRE_SEQS` record.
const MAX_QUEUE_EXPIRE_WAL_BATCH: usize = 4096;

struct ParsedQueuePut {
    object_id: u64,
    max_wait_ms: u64,
    spans: Vec<(u32, u32)>,
}

fn parse_queue_put_payload(payload: &[u8]) -> Result<ParsedQueuePut, DataError> {
    let mut r = BinReader::new(payload);
    let object_id = r.read_u64()?;
    let max_wait_ms = r.read_u64()?;
    let count = r.read_checked_count(4)?;
    let mut spans = Vec::with_capacity(count);
    for _ in 0..count {
        spans.push(r.read_bytes_span()?);
    }
    r.finish()?;
    Ok(ParsedQueuePut {
        object_id,
        max_wait_ms,
        spans,
    })
}

fn encode_counter_add_wal(object_id: u64, delta: i64) -> Vec<u8> {
    let mut w = BinWriter::with_capacity(17);
    w.write_u8(WAL_CMD_COUNTER_ADD);
    w.write_u64(object_id);
    w.write_i64(delta);
    w.into_vec()
}

fn encode_queue_expire_seqs_wal(object_id: u64, seqs: &[u64]) -> Vec<u8> {
    let mut w = BinWriter::with_capacity(13 + seqs.len() * 8);
    w.write_u8(WAL_CMD_QUEUE_EXPIRE_SEQS);
    w.write_u64(object_id);
    w.write_u32(seqs.len() as u32);
    for &s in seqs {
        w.write_u64(s);
    }
    w.into_vec()
}

/// Default automatic Raft log compaction threshold in applied log payload bytes (64 MiB).
/// Set [`DataServiceConfig::raft_compact_bytes`] to `0` to disable automatic Raft log compaction.
pub const DEFAULT_RAFT_COMPACT_BYTES: u64 = 64 * 1024 * 1024;

/// Default automatic Raft log compaction threshold in applied log entries since the last
/// snapshot (50,000 entries). Ignored when `raft_compact_bytes == 0`; set to `0` to trigger
/// solely on `raft_compact_bytes`.
pub const DEFAULT_RAFT_COMPACT_ENTRIES: u64 = 50_000;

/// Default number of trailing Raft log entries kept uncompacted when computing the compaction
/// target index so healthy slightly-lagging followers avoid spurious `InstallSnapshot` RPCs
/// when the underlying log supports partial prefix compaction.
pub const DEFAULT_RAFT_COMPACT_TRAILING_ENTRIES: u64 = 256;

/// Default maximum serialized Raft snapshot size (128 MiB) permitted for automatic
/// synchronous compaction.
///
/// `rvisor-infra-log` supports snapshots up to `MAX_TOTAL_SNAPSHOT_BYTES` (`u32::MAX`) via
/// Raft §7 chunked `InstallSnapshot`, so live state above the legacy 31.75 MiB single-frame
/// limit compacts and streams to lagging followers out of the box. Keeping a bounded default
/// ceiling (128 MiB) still protects against GiB-scale synchronous `encode_snapshot()` OOM and
/// heartbeat stalls until asynchronous off-loop snapshotting lands.
pub const DEFAULT_RAFT_MAX_SNAPSHOT_BYTES: u64 = 128 * 1024 * 1024;

/// Safety margin subtracted from the effective `raft_max_snapshot_bytes` ceiling before calling
/// `compact_up_to` so minor framing/lock-metadata variance never triggers a wasted synchronous
/// `encode_snapshot()` on the Raft actor thread.
const RAFT_SNAPSHOT_SAFETY_MARGIN_BYTES: u64 = 64 * 1024;

/// Backoff after pre-check detects estimated live state exceeds the configured snapshot ceiling.
const RAFT_COMPACT_OVERSIZED_PRECHECK_BACKOFF: Duration = Duration::from_secs(2);

/// Backoff if `compact_up_to` still rejects a snapshot for exceeding the Raft snapshot limit.
const RAFT_COMPACT_OVERSIZED_ERR_BACKOFF: Duration = Duration::from_secs(5);

/// Minimum configured `raft_compact_bytes` for adaptive snapshot-size scaling (`1 MiB`),
/// preserving exact threshold behavior for small unit-test thresholds.
const RAFT_COMPACT_ADAPTIVE_MIN_CFG_BYTES: u64 = 1024 * 1024;

/// Configuration for [`DataService`].
#[derive(Clone, Debug)]
pub struct DataServiceConfig {
    pub region_name: String,
    pub region_id: u32,
    pub server_id: u64,
    pub blob_spill_threshold: usize,
    pub remote_regions: HashMap<String, String>,
    /// Optional TLS 1.3 / mTLS (`rvisor-infra-svid`) client configuration for outbound
    /// cross-region `RVDT` links (`SyncDictDelta`, `SyncCounterDelta`, and `Global` forwarding).
    pub peer_tls_config: Option<Arc<ClientConfig>>,
    /// Optional TLS SNI [`ServerName`] for outbound cross-region links (defaults to
    /// [`crate::tls::DEFAULT_TLS_SERVER_NAME`] when `None`).
    pub peer_tls_server_name: Option<ServerName<'static>>,
    /// Automatic Raft log compaction threshold in applied log bytes since the last snapshot.
    /// Defaults to [`DEFAULT_RAFT_COMPACT_BYTES`] (64 MiB). Setting this to `0` disables
    /// automatic Raft log compaction completely.
    pub raft_compact_bytes: u64,
    /// Automatic Raft log compaction threshold in applied log entries since the last snapshot.
    /// Defaults to [`DEFAULT_RAFT_COMPACT_ENTRIES`] (50,000). Setting this to `0` disables the
    /// entry-count trigger (byte-threshold compaction remains active while
    /// `raft_compact_bytes > 0`).
    pub raft_compact_entries: u64,
    /// Trailing entries to leave uncompacted when computing the target compaction index
    /// (`applied_index.saturating_sub(raft_compact_trailing_entries)`). Defaults to
    /// [`DEFAULT_RAFT_COMPACT_TRAILING_ENTRIES`] (256).
    pub raft_compact_trailing_entries: u64,
    /// Maximum serialized snapshot size in bytes permitted for automatic Raft log compaction.
    /// Defaults to [`DEFAULT_RAFT_MAX_SNAPSHOT_BYTES`] (128 MiB) and is clamped to
    /// `rvisor_infra_log::raft::MAX_TOTAL_SNAPSHOT_BYTES`. Setting this to `0` disables automatic
    /// compaction. When estimated live state exceeds this ceiling, automatic compaction backs off
    /// cleanly without stalling the Raft event loop.
    pub raft_max_snapshot_bytes: u64,
    /// Consecutive cross-region sync/forward failures before a peer region transitions from
    /// [`RegionHealth::Degraded`] to [`RegionHealth::Blackout`]. Defaults to
    /// [`DEFAULT_BLACKOUT_FAILURE_THRESHOLD`] (3).
    pub blackout_failure_threshold: u32,
    /// Idle period (ms) with no `DictScan` on a dictionary before its derived ordered key index
    /// is dropped by [`DataService::tick_reaper`]. Defaults to
    /// [`DEFAULT_DICT_SCAN_INDEX_IDLE_MS`] (60,000 ms).
    pub dict_scan_index_idle_ms: u64,
    /// Sum what durable writes spend waiting for an object's gate and in the log's commit
    /// ([`DataService::durable_timing`]). Off by default: two clock reads per gate and commit.
    pub time_durable_writes: bool,
}

impl Default for DataServiceConfig {
    fn default() -> Self {
        Self {
            region_name: "local".into(),
            region_id: 1,
            server_id: generate_server_id(),
            blob_spill_threshold: DEFAULT_BLOB_SPILL_THRESHOLD,
            remote_regions: HashMap::new(),
            peer_tls_config: None,
            peer_tls_server_name: None,
            raft_compact_bytes: DEFAULT_RAFT_COMPACT_BYTES,
            raft_compact_entries: DEFAULT_RAFT_COMPACT_ENTRIES,
            raft_compact_trailing_entries: DEFAULT_RAFT_COMPACT_TRAILING_ENTRIES,
            raft_max_snapshot_bytes: DEFAULT_RAFT_MAX_SNAPSHOT_BYTES,
            blackout_failure_threshold: DEFAULT_BLACKOUT_FAILURE_THRESHOLD,
            dict_scan_index_idle_ms: DEFAULT_DICT_SCAN_INDEX_IDLE_MS,
            time_durable_writes: false,
        }
    }
}

enum PrimitiveBody {
    Ring(RingObject),
    Queue(Box<QueueObject>),
    Dict(DictObject),
    Counter(CounterObject),
    Lock(LockObject),
    Future(FutureObject),
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum SyncSendOutcome {
    /// All batches for this object succeeded over the link.
    Ok,
    /// Failed after testing the link with a connectivity error (`Io`/`Timeout`/`Draining`).
    ConnectivityFailed,
    /// Failed after testing the link with a non-connectivity peer error (or after an earlier batch
    /// already tested the link).
    PeerError,
    /// Failed locally before reaching the peer (e.g. single entry exceeds max frame size).
    LocalFailed,
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum ApplySlotStatus {
    Waiting,
    Ready,
    Failed,
    /// The writer was answered `Timeout` and has gone; the log still tracks the entry.
    Parked,
}

/// A write whose wait for its commit ran out while its entry was still in the log. It keeps its
/// place and its closure: if the entry commits after all, the closure runs in its turn, and the
/// object does not fall behind the log (#1991).
struct ParkedWrite {
    log: Arc<dyn DataLog>,
    sync_tok: u64,
    applied_index: Arc<Mutex<u64>>,
}

impl ParkedWrite {
    /// Ask the log once more. A commit moves the service's applied index as an acknowledged
    /// write would, so a later sync from the log does not apply the entry again.
    fn poll(&self) -> UnresolvedSync {
        let outcome = self.log.poll_unresolved(self.sync_tok);
        if let UnresolvedSync::Committed(index) = outcome {
            let mut applied = self.applied_index.lock().unwrap_or_else(|e| e.into_inner());
            if index > *applied {
                *applied = index;
            }
        }
        outcome
    }
}

impl Drop for ParkedWrite {
    fn drop(&mut self) {
        self.log.forget_unresolved(self.sync_tok);
    }
}

struct PendingApplySlot {
    order_key: u64,
    sync_tok: u64,
    generation: u64,
    status: ApplySlotStatus,
    apply: Option<Box<dyn FnOnce() + Send>>,
    parked: Option<ParkedWrite>,
}

struct ApplyQueueInner {
    stopping: bool,
    discarded: bool,
    next_order_key: u64,
    slots: VecDeque<PendingApplySlot>,
    waiters: usize,
    /// Listed in the service's `ApplyQueues` for as long as a slot is parked.
    watched: bool,
}

fn apply_or_abort<R>(target: impl FnOnce() -> String, apply: impl FnOnce() -> R) -> R {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(apply)).unwrap_or_else(|_| {
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr().lock(),
            "durable apply panicked for {}",
            target()
        );
        std::process::abort()
    })
}

const APPLY_STARTED: u64 = 1 << 32;

/// Per-object ordered post-sync apply queue enabling local WAL group-commit and Raft pipelining
/// across concurrent threads on the SAME object while strictly guaranteeing:
/// 1. In-memory state is NEVER mutated before commit/fdatasync succeeds, AND
/// 2. Concurrent durable mutations apply to memory in EXACT log submission order!
struct DurableApplyQueue {
    registry: Weak<ApplyQueues>,
    inner: Mutex<ApplyQueueInner>,
    pending_count: AtomicUsize,
    /// Durable applies on this object: the number running in the low half, the number ever
    /// started above it. Not decremented on unwind so an aborting apply stays visible to
    /// exporters until `apply_or_abort` aborts the process.
    apply_state: AtomicU64,
    object_id: u64,
    /// A slot was refused before append and slots made under its generation may remain.
    refused: AtomicBool,
    cv: Condvar,
}

impl DurableApplyQueue {
    fn new(registry: &Arc<ApplyQueues>, object_id: u64) -> Arc<Self> {
        Arc::new(Self {
            registry: Arc::downgrade(registry),
            inner: Mutex::new(ApplyQueueInner {
                stopping: false,
                discarded: false,
                next_order_key: 1,
                slots: VecDeque::new(),
                waiters: 0,
                watched: false,
            }),
            pending_count: AtomicUsize::new(0),
            apply_state: AtomicU64::new(0),
            object_id,
            refused: AtomicBool::new(false),
            cv: Condvar::new(),
        })
    }

    #[inline]
    fn pending_count(&self) -> usize {
        self.pending_count.load(Ordering::Acquire)
    }

    /// `None` while a durable apply on this object is in flight or unwinding. An export is whole
    /// if it reads the same mark before and after reading this object's state.
    #[inline]
    fn apply_mark(&self) -> Option<u64> {
        let mark = self.apply_state.load(Ordering::Acquire);
        mark.is_multiple_of(APPLY_STARTED).then_some(mark)
    }

    #[inline]
    fn apply_started(&self) {
        self.apply_state
            .fetch_add(APPLY_STARTED | 1, Ordering::AcqRel);
    }

    #[inline]
    fn apply_finished(&self) {
        self.apply_state.fetch_sub(1, Ordering::AcqRel);
    }

    fn last_order_key(&self) -> Option<u64> {
        if self.pending_count() == 0 {
            return None;
        }
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.slots.back().map(|s| s.order_key)
    }

    fn apply<R>(&self, f: impl FnOnce() -> R) -> R {
        apply_or_abort(
            || format!("object {}", self.object_id),
            || {
                self.apply_started();
                let res = f();
                // Not a drop guard: an apply that unwinds stays counted until the abort.
                self.apply_finished();
                res
            },
        )
    }

    /// The generation a new slot is made under, and whether it has a predecessor to depend on.
    fn submission_generation(&self, log: &dyn DataLog) -> (u64, Option<u64>) {
        if self.pending_count() != 0 {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            // A finished front is always drained before the queue lock is released.
            if let Some(front) = inner.slots.front() {
                return (front.generation, Some(front.generation));
            }
        }
        (log.refusal_generation(), None)
    }

    fn enqueue(
        &self,
        sync_tok: u64,
        generation: u64,
        apply: Box<dyn FnOnce() + Send>,
    ) -> Result<u64, DataError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.discarded {
            return Err(DataError::Timeout(
                "service stopped during durable admission".into(),
            ));
        }
        let order_key = guard.next_order_key;
        guard.next_order_key += 1;
        guard.slots.push_back(PendingApplySlot {
            order_key,
            sync_tok,
            generation,
            status: ApplySlotStatus::Waiting,
            apply: Some(apply),
            parked: None,
        });
        self.pending_count.fetch_add(1, Ordering::Release);
        Ok(order_key)
    }

    /// Pop every slot at the front whose outcome is known and apply the committed ones in
    /// order. A missing receipt stops the drain even if another slot already has its receipt.
    fn drain_front(&self, guard: &mut ApplyQueueInner, synced_tok: u64) {
        let mut drained = 0usize;
        while let Some(front) = guard.slots.front_mut() {
            let was_parked = front.status == ApplySlotStatus::Parked;
            let mut parked_index = 0;
            if was_parked {
                let outcome = front
                    .parked
                    .as_ref()
                    .map_or(UnresolvedSync::Lost, ParkedWrite::poll);
                front.status = match outcome {
                    UnresolvedSync::Pending => break,
                    UnresolvedSync::Committed(index) => {
                        parked_index = index;
                        ApplySlotStatus::Ready
                    }
                    UnresolvedSync::Lost => {
                        // An abandoned handle may also have been refused before append.
                        self.refused.store(true, Ordering::Release);
                        ApplySlotStatus::Failed
                    }
                };
            }
            let synced = front.sync_tok > 0 && front.sync_tok <= synced_tok;
            if front.status == ApplySlotStatus::Waiting && !synced {
                break;
            }
            let mut item = guard.slots.pop_front().unwrap();
            drained += 1;
            if item.status != ApplySlotStatus::Failed
                && let Some(apply_fn) = item.apply.take()
            {
                let registry = was_parked.then(|| self.registry.upgrade()).flatten();
                if let Some(registry) = &registry {
                    registry.parked_apply_started();
                }
                self.apply(apply_fn);
                // Not a drop guard: an apply that unwinds stays counted until the abort.
                if let Some(registry) = &registry {
                    registry.parked_apply_finished(parked_index);
                }
            }
        }
        if drained > 0 {
            self.pending_count.fetch_sub(drained, Ordering::Release);
            if guard.watched
                && !guard
                    .slots
                    .iter()
                    .any(|slot| slot.status == ApplySlotStatus::Parked)
                && let Some(registry) = self.registry.upgrade()
            {
                registry.remove(self);
                guard.watched = false;
            }
            if guard.waiters > 0 {
                self.cv.notify_all();
            }
        }
    }

    /// Wait for a drain by another thread. Nothing wakes a waiter when a parked write at the
    /// front resolves, so with one there the wait is short and the caller asks again.
    fn wait_for_drain<'a>(
        &self,
        mut guard: MutexGuard<'a, ApplyQueueInner>,
        remaining: Option<Duration>,
    ) -> MutexGuard<'a, ApplyQueueInner> {
        let parked_front = guard
            .slots
            .front()
            .is_some_and(|f| f.status == ApplySlotStatus::Parked);
        guard.waiters += 1;
        let timeout = if parked_front {
            Some(
                remaining
                    .unwrap_or(Duration::MAX)
                    .min(Duration::from_millis(1)),
            )
        } else {
            remaining
        };
        guard = if let Some(timeout) = timeout {
            self.cv
                .wait_timeout(guard, timeout)
                .unwrap_or_else(|e| e.into_inner())
                .0
        } else {
            self.cv.wait(guard).unwrap_or_else(|e| e.into_inner())
        };
        guard.waiters -= 1;
        guard
    }

    /// Leave a write whose wait ran out in its place, with the means to learn its outcome.
    fn park(self: &Arc<Self>, order_key: u64, parked: ParkedWrite, registry: &Arc<ApplyQueues>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.slots.iter_mut().find(|s| s.order_key == order_key) {
            slot.status = ApplySlotStatus::Parked;
            slot.parked = Some(parked);
            self.cv.notify_all();
            if !guard.watched {
                registry.watch(self);
                guard.watched = true;
            }
            self.drain_front(&mut guard, 0);
        }
    }

    fn wake_waiters(&self) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.waiters > 0 {
            self.cv.notify_all();
        }
    }

    fn stop_waits(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.stopping = true;
        self.cv.notify_all();
    }

    fn discard(&self, log: &dyn DataLog) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.stopping = true;
        guard.discarded = true;
        for slot in guard.slots.drain(..) {
            if slot.status == ApplySlotStatus::Waiting && slot.sync_tok != 0 {
                log.forget_unresolved(slot.sync_tok);
            }
        }
        self.pending_count.store(0, Ordering::Release);
        if std::mem::take(&mut guard.watched)
            && let Some(registry) = self.registry.upgrade()
        {
            registry.remove(self);
        }
        self.cv.notify_all();
    }

    /// One-shot monotonic drain for logs with monotonic `sync_tok` (`LocalWalDataLog`):
    /// the first thread woken after `fdatasync` drains ALL front slots whose `sync_tok <= synced_tok`
    /// in exact ascending `order_key` order without waiting for other threads to wake from the OS!
    fn drain_synced(&self, my_order_key: u64, synced_tok: u64) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.drain_front(&mut guard, synced_tok);
        !guard.slots.iter().any(|s| s.order_key == my_order_key)
    }

    fn mark_and_drain_nonblocking(&self, order_key: u64, committed: bool) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.slots.iter_mut().find(|s| s.order_key == order_key) {
            slot.status = if committed {
                ApplySlotStatus::Ready
            } else {
                ApplySlotStatus::Failed
            };
            if !committed {
                slot.apply = None;
                if guard.waiters != 0 {
                    self.cv.notify_all();
                }
            }
        }
        self.drain_front(&mut guard, 0);
        !guard.slots.iter().any(|s| s.order_key == order_key)
    }

    fn wait_drained(&self, order_key: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            self.drain_front(&mut guard, 0);
            // Graceful shutdown lets admitted writers deliver their receipts in order. A
            // parked predecessor can outlive shutdown; final discard wakes every waiter.
            if !guard.slots.iter().any(|s| s.order_key == order_key)
                || (guard.stopping
                    && guard
                        .slots
                        .front()
                        .is_some_and(|s| s.status == ApplySlotStatus::Parked))
            {
                return;
            }
            guard = self.wait_for_drain(guard, None);
        }
    }

    fn finish_and_drain(&self, order_key: u64, committed: bool) {
        if !self.mark_and_drain_nonblocking(order_key, committed) {
            self.wait_drained(order_key);
        }
    }

    /// A read captures a finite tail. Only an actor round orders a parked receipt against it.
    fn wait_in_flight(&self, read_log: Option<&dyn DataLog>) -> Result<(), DataError> {
        if self.pending_count() == 0 {
            return Ok(());
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(target) = guard.slots.back().map(|s| s.order_key) else {
            return Ok(());
        };
        let mut actor_round = read_log;
        loop {
            if guard.stopping {
                return Err(DataError::Draining("service is shutting down".into()));
            }
            self.drain_front(&mut guard, 0);
            match guard.slots.front() {
                Some(f) if f.order_key <= target && f.status == ApplySlotStatus::Parked => {
                    let Some(log) = actor_round.take() else {
                        return Ok(());
                    };
                    drop(guard);
                    log.actor_read_index()?;
                    guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                }
                Some(f) if f.order_key <= target => guard = self.wait_for_drain(guard, None),
                _ => return Ok(()),
            }
        }
    }

    /// Drain any already-completed front slots without blocking and return `true` if the queue is
    /// now empty.
    fn try_drain_empty(&self) -> bool {
        if self.pending_count() == 0 {
            return true;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.drain_front(&mut guard, 0);
        guard.slots.is_empty()
    }

    fn wait_empty(&self, service: &DataService) -> Result<(), DataError> {
        if self.pending_count() == 0 {
            return Ok(());
        }
        self.wait_until(
            service,
            Instant::now() + service.log.proposal_timeout(),
            |inner| inner.slots.is_empty(),
        )
    }

    fn wait_until(
        &self,
        service: &DataService,
        deadline: Instant,
        done: impl Fn(&ApplyQueueInner) -> bool,
    ) -> Result<(), DataError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || service.is_shutdown() {
                return Err(DataError::Timeout(
                    "waiting for a preceding durable write".into(),
                ));
            }
            self.drain_front(&mut guard, 0);
            if done(&guard) {
                return Ok(());
            }
            guard = self.wait_for_drain(
                guard,
                Some(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }
}

/// The objects with a parked write. Nobody may touch such an object again before the write
/// commits, and a consumer may already be asleep waiting for it, so the reaper's tick asks for
/// the outcomes.
#[derive(Default)]
struct ApplyQueues {
    // A session can unlink an object while a writer still owns its entry. Track entry lifetime
    // independently of catalog membership for forced sync and shutdown.
    live: Mutex<HashMap<u64, Weak<ObjectEntry>>>,
    queues: Mutex<HashMap<usize, Arc<DurableApplyQueue>>>,
    /// Applies of writes that were parked: the number running in the low half, the number ever
    /// started above it. Drains on different objects can overlap.
    parked_applies: AtomicU64,
    /// Highest log index of a parked write applied since the last restore.
    parked_index: AtomicU64,
    restores: AtomicU64,
}

const PARKED_APPLY_STARTED: u64 = 1 << 32;

impl ApplyQueues {
    /// `None` while a parked write is being applied. An export is whole if it read this before
    /// and reads the same value after.
    fn parked_apply_mark(&self) -> Option<u64> {
        let mark = self.parked_applies.load(Ordering::Acquire);
        mark.is_multiple_of(PARKED_APPLY_STARTED).then_some(mark)
    }

    #[cfg(test)]
    fn collect_deltas<T>(&self, collect: impl FnOnce() -> T) -> Option<T> {
        let mark = self.parked_apply_mark()?;
        let deltas = collect();
        #[cfg(test)]
        if let Some(pause) = parked_export::AFTER_COLLECT.take() {
            pause();
        }
        (self.parked_apply_mark() == Some(mark)).then_some(deltas)
    }

    fn collect_deltas_for<T>(
        &self,
        queue: &DurableApplyQueue,
        collect: impl FnOnce() -> T,
    ) -> Option<T> {
        let parked_mark = self.parked_apply_mark()?;
        let entry_mark = queue.apply_mark()?;
        let deltas = collect();
        #[cfg(test)]
        if let Some(pause) = parked_export::AFTER_COLLECT.take() {
            pause();
        }
        (self.parked_apply_mark() == Some(parked_mark) && queue.apply_mark() == Some(entry_mark))
            .then_some(deltas)
    }

    fn parked_apply_started(&self) {
        self.parked_applies
            .fetch_add(PARKED_APPLY_STARTED | 1, Ordering::AcqRel);
    }

    fn parked_apply_finished(&self, index: u64) {
        self.parked_index.fetch_max(index, Ordering::AcqRel);
        self.parked_applies.fetch_sub(1, Ordering::AcqRel);
    }

    /// A restore replaced the image. A capture that began before it holds the old bodies, so
    /// the restore is counted before the floor is lowered.
    fn image_replaced(&self) {
        self.restores.fetch_add(1, Ordering::AcqRel);
        self.parked_index.store(0, Ordering::Release);
    }

    /// As `parked_apply_mark`, and refused while any write is parked: its entry may be below the
    /// index the image is labelled with.
    fn snapshot_mark(&self) -> Result<(u64, u64), DataError> {
        let queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        self.parked_apply_mark()
            .filter(|_| queues.is_empty())
            .map(|mark| (mark, self.restores.load(Ordering::Acquire)))
            .ok_or_else(|| DataError::Timeout("snapshot deferred for a parked write".into()))
    }

    fn live_entries(&self) -> Vec<Arc<ObjectEntry>> {
        self.live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter_map(Weak::upgrade)
            .collect()
    }

    fn watch(&self, queue: &Arc<DurableApplyQueue>) {
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(Arc::as_ptr(queue).addr(), Arc::clone(queue));
    }

    fn remove(&self, queue: &DurableApplyQueue) {
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&std::ptr::from_ref(queue).addr());
    }

    fn queues(&self) -> Vec<Arc<DurableApplyQueue>> {
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    fn poll(&self) {
        for q in self.queues() {
            let mut guard = q.inner.lock().unwrap_or_else(|e| e.into_inner());
            q.drain_front(&mut guard, 0);
        }
    }
}

struct PipelinedWalPayload<'a> {
    prefix: &'a [u8],
    payload: &'a [u8],
}

#[must_use = "a pending write holds a slot in its object's apply queue and a handle in the log until `finish_pipelined_commit` takes it"]
enum PipelinedEnqueue<'a, R> {
    Immediate(R),
    Pending {
        reservation: ApplyReservation<'a>,
        sync_tok: u64,
        result_cell: Arc<(AtomicBool, Mutex<Option<R>>)>,
    },
}

/// Owns the reservation from insertion through handoff to the receipt waiter.
struct ApplyReservation<'a> {
    service: &'a DataService,
    queue: Cow<'a, Arc<DurableApplyQueue>>,
    order_key: u64,
    submitted: Option<u64>,
    armed: bool,
}

impl ApplyReservation<'_> {
    fn park(&self, sync_tok: u64) {
        self.queue.park(
            self.order_key,
            ParkedWrite {
                log: self.service.log.clone(),
                applied_index: self.service.applied_index.clone(),
                sync_tok,
            },
            &self.service.apply_queues,
        );
    }
}

impl Drop for ApplyReservation<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(token) = self.submitted {
            if self.service.log.is_unresolved(token) {
                self.park(token);
                return;
            }
            // Logs without pollable handles finish synchronously on abandonment.
            let receipt = self.service.log.wait_synced_index(token);
            if let Ok(index) = receipt {
                if self.service.log.is_replicated() {
                    self.service.set_applied_index(index);
                }
                self.queue.mark_and_drain_nonblocking(self.order_key, true);
                return;
            } else if self.service.log.is_unresolved(token) {
                self.park(token);
                return;
            }
        }
        self.queue.mark_and_drain_nonblocking(self.order_key, false);
    }
}

struct OwnedFastPathPin {
    entry: Arc<ObjectEntry>,
    seqs: Vec<u64>,
    active: bool,
}

impl OwnedFastPathPin {
    fn new(entry: Arc<ObjectEntry>, seqs: Vec<u64>) -> Self {
        let active = !seqs.is_empty();
        Self {
            entry,
            seqs,
            active,
        }
    }

    fn commit(mut self) {
        self.active = false;
        let PrimitiveBody::Queue(ref queue) = self.entry.body else {
            unreachable!();
        };
        queue.commit_fast_path_seqs(&self.seqs);
    }
}

impl Drop for OwnedFastPathPin {
    fn drop(&mut self) {
        if !self.active || self.seqs.is_empty() {
            return;
        }
        let PrimitiveBody::Queue(ref queue) = self.entry.body else {
            unreachable!();
        };
        queue.unpin_fast_path_seqs(&self.seqs);
    }
}

struct OwnedAckPin {
    entry: Arc<ObjectEntry>,
    clock: Arc<dyn Clock>,
    dids: Vec<u64>,
    seqs: Vec<u64>,
    active: bool,
}

impl OwnedAckPin {
    fn new(
        entry: Arc<ObjectEntry>,
        clock: Arc<dyn Clock>,
        (dids, seqs): (Vec<u64>, Vec<u64>),
    ) -> Self {
        let active = !seqs.is_empty();
        Self {
            entry,
            clock,
            dids,
            seqs,
            active,
        }
    }

    fn commit(mut self) -> u32 {
        self.active = false;
        let PrimitiveBody::Queue(ref queue) = self.entry.body else {
            unreachable!();
        };
        queue.commit_ack_dids_and_seqs_raw(&self.dids, &self.seqs)
    }
}

impl Drop for OwnedAckPin {
    fn drop(&mut self) {
        if !self.active || self.dids.is_empty() {
            return;
        }
        let PrimitiveBody::Queue(ref queue) = self.entry.body else {
            unreachable!();
        };
        queue.unpin_ack_dids(&self.dids, self.clock.as_ref());
    }
}

struct OwnedExpireFlushGuard {
    entry: Arc<ObjectEntry>,
    seqs: Vec<u64>,
    active: bool,
}

impl OwnedExpireFlushGuard {
    fn new(entry: Arc<ObjectEntry>, seqs: Vec<u64>) -> Self {
        let active = !seqs.is_empty();
        Self {
            entry,
            seqs,
            active,
        }
    }

    fn commit(mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let PrimitiveBody::Queue(ref queue) = self.entry.body else {
            unreachable!();
        };
        queue.commit_expire_seqs_and_unclaim(&self.seqs);
        #[cfg(test)]
        if let Some(pause) = parked_export::AFTER_EXPIRY.take() {
            pause();
        }
    }
}

impl Drop for OwnedExpireFlushGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let PrimitiveBody::Queue(ref queue) = self.entry.body else {
            unreachable!();
        };
        queue.unclaim_expire_flush();
    }
}

/// Complete buffered request frame eligible for pipelined durable-burst coalescing in
/// `DataServer::handle_connection`.
/// Outcome of [`DataService::try_ring_fetch_or_park`].
pub(crate) enum TryRingFetch {
    Ready,
    Parked,
    FallbackToWorker,
}

pub(crate) struct BufferedBurstFrame {
    pub hdr: FrameHeader,
    pub payload: Vec<u8>,
}

enum BurstOpAction {
    CounterAdd {
        delta: i64,
        payload: Vec<u8>,
    },
    DictPut {
        pairs: Vec<(Vec<u8>, StoredValue)>,
        now_ms: u64,
    },
    DictDelete {
        keys: Vec<Vec<u8>>,
        now_ms: u64,
    },
    RingAppend {
        stored: Vec<StoredValue>,
    },
    QueuePut {
        max_wait_ms: u64,
        stored: Vec<StoredValue>,
    },
}

struct PreparedBurstItem {
    slot_idx: usize,
    entry: Arc<ObjectEntry>,
    action: BurstOpAction,
}

type BurstOutputSlots = Mutex<Vec<Option<Result<Vec<u8>, DataError>>>>;
type SharedBurstOutputs = Arc<BurstOutputSlots>;
type StoredBatchWithWire = (
    Result<Vec<StoredValue>, DataError>,
    Vec<u8>,
    Option<Arc<Vec<u8>>>,
);

struct PendingBurstDrain<'a> {
    reservation: ApplyReservation<'a>,
    sync_tok: u64,
    applied: Arc<AtomicBool>,
    slots: Vec<usize>,
}

enum BurstPrepareResult {
    Pipelineable(PreparedBurstItem),
    /// Frame requires synchronous single-frame execution after flushing prior enqueued ops
    /// (e.g. bounded counter, remote-global proxy, non-durable op, empty no-op batch, or a
    /// catalog lookup error behind pending work).
    FallbackSync(BufferedBurstFrame),
    /// Frame failed pure validation/lookup before touching any object state.
    ImmediateErr(FrameHeader, DataError),
}

const REAPER_IDLE: u8 = 0;
const REAPER_REGISTERED: u8 = 1;
const REAPER_RETIRED: u8 = 2;
static NEXT_REAPER_KEY: AtomicU64 = AtomicU64::new(1);

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Retirement {
    Deleted = 1,
    Resynced = 2,
    /// Rolled back while an append of its creation could still commit.
    Unconfirmed = 3,
    /// A `WAL_CMD_DELETE_OBJECT` append ended with an unknown outcome (`Timeout`/`Io`).
    DeleteUnconfirmed = 4,
}

impl Retirement {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Deleted),
            2 => Some(Self::Resynced),
            3 => Some(Self::Unconfirmed),
            4 => Some(Self::DeleteUnconfirmed),
            _ => None,
        }
    }
}

#[derive(Default)]
struct DurableGate {
    serial_pending: bool,
    // Captured before state-dependent preparation can observe a predecessor's pins.
    generation: u64,
    /// The generation to depend on: set only when a slot was waiting at that moment.
    dependency: Option<u64>,
}

struct ObjectEntry {
    meta: ObjectMeta,
    create_params: CreateOrOpenReq,
    /// Raft term in which this entry was created or restored (`0` for local WAL / pre-sync).
    synced_term: u64,
    /// Fast-path Acquire load ONLY flipped to `true` AFTER `WAL_CMD_CREATE_OBJECT` has committed.
    logged_in_wal_fast: AtomicBool,
    /// Key of this entry in `ReaperRegistry`, unique per entry: a snapshot restore builds new
    /// entries under the same object ids, and the two must not share a registry slot.
    reaper_key: u64,
    /// `REAPER_IDLE`, `REAPER_REGISTERED` (in `local` for Ring/Dict, `leader` for Queue/Lock) or
    /// `REAPER_RETIRED` (left the catalog; never registered again). Written only under the
    /// registry lock of the entry's kind.
    reaper_state: AtomicU8,
    /// Atomic retirement state (`0` = live, otherwise [`Retirement`] discriminant). Stored outside
    /// `durable_gate` so WAL replay (which holds `applied_index`) can retire deleted entries
    /// without violating the `durable_gate -> applied_index` lock order.
    retired: AtomicU8,
    /// Serializes `WAL_CMD_CREATE_OBJECT` logging so no concurrent thread can race ahead of it.
    wal_create_mu: Mutex<bool>,
    /// An append of the CREATE ended in `Timeout`, so it can still commit.
    create_append_timed_out: AtomicBool,
    /// Per-object durable write gate serializing durable WAL append + in-memory mutation order.
    /// Untouched on non-durable hot paths (`durable == false`).
    durable_gate: Mutex<DurableGate>,
    /// Ordered post-sync apply queue for local WAL group-commit and Raft pipelining.
    pending_applies: Arc<DurableApplyQueue>,
    /// Every record ordered on this object below this log index has been applied.
    settled_through: AtomicU64,
    body: PrimitiveBody,
}

impl Drop for ObjectEntry {
    fn drop(&mut self) {
        if let Some(registry) = self.pending_applies.registry.upgrade() {
            registry
                .live
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.reaper_key);
        }
    }
}

impl ObjectEntry {
    fn registered(
        queues: &Arc<ApplyQueues>,
        meta: ObjectMeta,
        create_params: CreateOrOpenReq,
        logged: bool,
        synced_term: u64,
        body: PrimitiveBody,
    ) -> Arc<Self> {
        let reaper_key = NEXT_REAPER_KEY.fetch_add(1, Ordering::Relaxed);
        let entry = Arc::new(Self {
            pending_applies: DurableApplyQueue::new(queues, meta.object_id),
            meta,
            create_params,
            synced_term,
            logged_in_wal_fast: AtomicBool::new(logged),
            reaper_key,
            reaper_state: AtomicU8::new(REAPER_IDLE),
            retired: AtomicU8::new(0),
            wal_create_mu: Mutex::new(logged),
            create_append_timed_out: AtomicBool::new(false),
            durable_gate: Mutex::default(),
            settled_through: AtomicU64::new(0),
            body,
        });
        queues
            .live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(reaper_key, Arc::downgrade(&entry));
        entry
    }

    #[inline]
    fn reaper_registered(&self) -> bool {
        self.reaper_state.load(Ordering::Acquire) == REAPER_REGISTERED
    }

    #[inline]
    fn retirement(&self) -> Option<Retirement> {
        Retirement::from_u8(self.retired.load(Ordering::Acquire))
    }

    #[inline]
    fn retire_if_live(&self, r: Retirement) {
        let _ = self
            .retired
            .compare_exchange(0, r as u8, Ordering::AcqRel, Ordering::Acquire);
    }

    #[inline]
    fn retire_deleted(&self) {
        self.retire_over_unconfirmed_delete(Retirement::Deleted);
    }

    #[inline]
    fn retire_confirmed_deleted(&self) {
        let mut cur = self.retired.load(Ordering::Acquire);
        loop {
            if matches!(
                Retirement::from_u8(cur),
                Some(Retirement::Deleted | Retirement::Resynced)
            ) {
                return;
            }
            match self.retired.compare_exchange_weak(
                cur,
                Retirement::Deleted as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(next) => cur = next,
            }
        }
    }

    #[inline]
    fn retire_resynced(&self) {
        self.retire_over_unconfirmed_delete(Retirement::Resynced);
    }

    #[inline]
    fn retire_over_unconfirmed_delete(&self, target: Retirement) {
        let mut cur = self.retired.load(Ordering::Acquire);
        loop {
            if matches!(
                Retirement::from_u8(cur),
                Some(Retirement::Deleted | Retirement::Resynced | Retirement::Unconfirmed)
            ) {
                return;
            }
            match self.retired.compare_exchange_weak(
                cur,
                target as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    fn needs_local_tick(&self) -> bool {
        match &self.body {
            PrimitiveBody::Ring(r) => r.has_async_waiters_locked(),
            PrimitiveBody::Dict(d) => d.has_scan_index_locked(),
            PrimitiveBody::Queue(_)
            | PrimitiveBody::Lock(_)
            | PrimitiveBody::Future(_)
            | PrimitiveBody::Counter(_) => false,
        }
    }

    fn needs_leader_tick(&self) -> bool {
        match &self.body {
            PrimitiveBody::Queue(q) => q.needs_tick(),
            PrimitiveBody::Lock(l) => l.needs_tick(),
            PrimitiveBody::Ring(_)
            | PrimitiveBody::Dict(_)
            | PrimitiveBody::Future(_)
            | PrimitiveBody::Counter(_) => false,
        }
    }

    fn close_and_wake(&self) {
        match &self.body {
            PrimitiveBody::Ring(r) => r.close_and_wake(),
            PrimitiveBody::Queue(q) => {
                q.close_and_wake();
                self.pending_applies.wake_waiters();
            }
            PrimitiveBody::Lock(l) => l.close_and_wake(),
            PrimitiveBody::Future(f) => f.close_and_wake(),
            PrimitiveBody::Dict(_) | PrimitiveBody::Counter(_) => {}
        }
    }

    fn wake_waiters(&self) {
        match &self.body {
            PrimitiveBody::Ring(r) => r.wake_waiters(),
            PrimitiveBody::Queue(q) => {
                q.wake_waiters();
                self.pending_applies.wake_waiters();
            }
            PrimitiveBody::Lock(l) => l.wake_waiters(),
            PrimitiveBody::Future(f) => f.wake_waiters(),
            PrimitiveBody::Dict(_) | PrimitiveBody::Counter(_) => {}
        }
    }

    fn collect_live_blobs(&self, out: &mut HashSet<BlobId>) {
        match &self.body {
            PrimitiveBody::Ring(r) => r.collect_live_blobs(out),
            PrimitiveBody::Queue(q) => q.collect_live_blobs(out),
            PrimitiveBody::Dict(d) => d.collect_live_blobs(out),
            PrimitiveBody::Future(f) => f.collect_live_blobs(out),
            PrimitiveBody::Counter(_) | PrimitiveBody::Lock(_) => {}
        }
    }

    fn logged_counter_error(&self, replicated: bool, err: DataError) -> DataError {
        if !replicated
            && !self.meta.durable_default
            && matches!(
                err,
                DataError::BoundViolated { .. } | DataError::InvalidArgument(_)
            )
        {
            DataError::Timeout(format!(
                "write is logged but the live counter could not take it: {err}"
            ))
        } else {
            err
        }
    }

    fn needs_creation_record(&self, replicated: bool) -> bool {
        self.meta.remote_object_id.is_none()
            && (replicated || !self.meta.ephemeral || self.meta.durable_default)
    }

    fn is_remote_global(&self, local_region: &str) -> bool {
        self.meta.consistency == Consistency::Global
            && !self.meta.home_region.is_empty()
            && self.meta.home_region != local_region
            && self.meta.remote_object_id.is_some()
    }
}

struct CatalogState {
    next_object_id: u64,
    by_id: HashMap<u64, Arc<ObjectEntry>, FastBuildHasher>,
    /// Named objects grouped by namespace, each namespace ordered ascending by name.
    /// Sole owner of the name index (zero-allocation open lookups and ordered `ObjectScan` pages).
    by_name: HashMap<String, BTreeMap<String, u64>, FastBuildHasher>,
}

/// Coverage comparison between the full-catalog reference scan and [`ReaperRegistry`] for
/// invariant tests.
#[doc(hidden)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReaperCoverageReport {
    pub missing_local: Vec<u64>,
    pub missing_leader: Vec<u64>,
    pub missing_standalone: Vec<(u64, u64)>,
    /// Objects whose registered state disagrees with their presence in the registry.
    pub inconsistent: Vec<u64>,
    pub full_scan_local: usize,
    pub full_scan_leader: usize,
    pub full_scan_standalone: usize,
    pub registered_local: usize,
    pub registered_leader: usize,
    pub registered_standalone: usize,
}

impl ReaperCoverageReport {
    pub fn is_complete(&self) -> bool {
        self.missing_local.is_empty()
            && self.missing_leader.is_empty()
            && self.missing_standalone.is_empty()
            && self.inconsistent.is_empty()
    }
}

/// Active-object registry for [`DataService::tick_reaper`], keyed by `ObjectEntry::reaper_key`.
///
/// Lock-order invariant: `local`, `leader`, and `standalone` are pure leaf locks (never held
/// while acquiring `catalog`, `sessions`, `durable_gate`, or any primitive inner lock). When
/// more than one is touched in the same scope (`restore_snapshot_unlocked`, audit), they are
/// acquired in fixed order `local -> leader -> standalone`.
///
/// On a follower `leader` is a superset of what a tick would find: a lease that runs out or is
/// force-released with its session writes no record, so the lock stays registered until a
/// release, a delete, a restore, or this node's first tick as leader.
struct ReaperRegistry {
    local: Mutex<ReaperMap>,
    leader: Mutex<ReaperMap>,
    /// `(expires_at_ms, object_id, reaper_key)`.
    standalone: Mutex<BTreeSet<(u64, u64, u64)>>,
    visit_count: AtomicU64,
}

type ReaperMap = HashMap<u64, Weak<ObjectEntry>, FastBuildHasher>;

impl ReaperRegistry {
    fn new() -> Self {
        Self {
            local: Mutex::new(HashMap::with_hasher(FastBuildHasher::new())),
            leader: Mutex::new(HashMap::with_hasher(FastBuildHasher::new())),
            standalone: Mutex::new(BTreeSet::new()),
            visit_count: AtomicU64::new(0),
        }
    }

    #[inline]
    fn register_in(map_mu: &Mutex<ReaperMap>, entry: &Arc<ObjectEntry>) {
        if entry.reaper_state.load(Ordering::Acquire) != REAPER_IDLE {
            return;
        }
        let mut g = map_mu.lock().unwrap_or_else(|e| e.into_inner());
        if entry.reaper_state.load(Ordering::Acquire) != REAPER_IDLE {
            return;
        }
        g.insert(entry.reaper_key, Arc::downgrade(entry));
        entry
            .reaper_state
            .store(REAPER_REGISTERED, Ordering::Release);
    }

    #[inline]
    fn register_local(&self, entry: &Arc<ObjectEntry>) {
        Self::register_in(&self.local, entry);
    }

    #[inline]
    fn register_leader(&self, entry: &Arc<ObjectEntry>) {
        Self::register_in(&self.leader, entry);
    }

    /// Remove `entry` and leave it in `state`. Returns whether it was registered.
    fn remove_in(map_mu: &Mutex<ReaperMap>, entry: &ObjectEntry, state: u8) -> bool {
        let mut g = map_mu.lock().unwrap_or_else(|e| e.into_inner());
        let prev = entry.reaper_state.load(Ordering::Acquire);
        if prev == REAPER_RETIRED {
            return false;
        }
        g.remove(&entry.reaper_key);
        entry.reaper_state.store(state, Ordering::Release);
        if g.is_empty() && g.capacity() > 1024 {
            g.shrink_to(0);
        }
        prev == REAPER_REGISTERED
    }

    /// Race-free unregister protocol (zero lock nesting):
    /// 1. Remove from the registry map and set `REAPER_IDLE` under the leaf lock.
    /// 2. Re-check `needs_tick()` under the primitive's own lock, synchronizing with any mutator
    ///    that raced with step 1: either the mutator locked the primitive first (so step 2 sees
    ///    its state and re-registers) or step 2 unlocked first (so the mutator's `Acquire` load
    ///    sees `REAPER_IDLE` and re-registers).
    fn unregister_local_if_idle(&self, entry: &Arc<ObjectEntry>) {
        if Self::remove_in(&self.local, entry, REAPER_IDLE) && entry.needs_local_tick() {
            self.register_local(entry);
        }
    }

    fn unregister_leader_if_idle(&self, entry: &Arc<ObjectEntry>) {
        if Self::remove_in(&self.leader, entry, REAPER_IDLE) && entry.needs_leader_tick() {
            self.register_leader(entry);
        }
    }

    fn register_standalone(&self, entry: &ObjectEntry) {
        if let Some(exp) = entry.meta.standalone_expires_at_ms {
            self.standalone
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert((exp, entry.meta.object_id, entry.reaper_key));
        }
    }

    /// `entry` has left the catalog: drop it from the registry and refuse it from now on, so an
    /// operation that still holds it cannot put it back.
    fn retire(&self, entry: &ObjectEntry) {
        if let Some(exp) = entry.meta.standalone_expires_at_ms {
            self.standalone
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&(exp, entry.meta.object_id, entry.reaper_key));
        }
        match entry.meta.kind {
            ObjectKind::Ring | ObjectKind::Dict => {
                Self::remove_in(&self.local, entry, REAPER_RETIRED);
            }
            ObjectKind::Queue | ObjectKind::Lock | ObjectKind::RLock | ObjectKind::RWLock => {
                Self::remove_in(&self.leader, entry, REAPER_RETIRED);
            }
            ObjectKind::Future | ObjectKind::Counter => {}
        }
    }

    fn snapshot_active(map_mu: &Mutex<ReaperMap>) -> Vec<Arc<ObjectEntry>> {
        let mut g = map_mu.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(g.len());
        g.retain(|_, weak| {
            if let Some(arc) = weak.upgrade() {
                out.push(arc);
                true
            } else {
                false
            }
        });
        if g.is_empty() && g.capacity() > 1024 {
            g.shrink_to(0);
        }
        out
    }

    fn snapshot_local(&self) -> Vec<Arc<ObjectEntry>> {
        Self::snapshot_active(&self.local)
    }

    fn snapshot_leader(&self) -> Vec<Arc<ObjectEntry>> {
        Self::snapshot_active(&self.leader)
    }

    fn pop_expired_standalone(&self, now_ms: u64) -> Vec<(u64, u64)> {
        let mut g = self.standalone.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        while let Some(&(exp, oid, key)) = g.first() {
            if exp > now_ms {
                break;
            }
            g.pop_first();
            out.push((oid, key));
        }
        out
    }

    /// A snapshot restore replaced the catalog: retire every entry it replaced and install the
    /// registry built from the restored ones.
    fn replace_all(
        &self,
        replaced: &[Arc<ObjectEntry>],
        new_leader: ReaperMap,
        new_standalone: BTreeSet<(u64, u64, u64)>,
    ) {
        let mut local = self.local.lock().unwrap_or_else(|e| e.into_inner());
        let mut leader = self.leader.lock().unwrap_or_else(|e| e.into_inner());
        let mut standalone = self.standalone.lock().unwrap_or_else(|e| e.into_inner());
        for old in replaced {
            old.reaper_state.store(REAPER_RETIRED, Ordering::Release);
        }
        local.clear();
        *leader = new_leader;
        *standalone = new_standalone;
    }
}

impl CatalogState {
    #[inline]
    fn get_by_name(&self, namespace: &str, name: &str) -> Option<u64> {
        self.by_name.get(namespace)?.get(name).copied()
    }

    #[inline]
    fn insert_by_name(&mut self, namespace: &str, name: String, object_id: u64) {
        if let Some(ns_map) = self.by_name.get_mut(namespace) {
            ns_map.insert(name, object_id);
        } else {
            let mut ns_map = BTreeMap::new();
            ns_map.insert(name, object_id);
            self.by_name.insert(namespace.to_owned(), ns_map);
        }
    }

    #[inline]
    fn remove_by_name(&mut self, namespace: &str, name: &str) {
        if let Some(ns_map) = self.by_name.get_mut(namespace) {
            ns_map.remove(name);
            if ns_map.is_empty() {
                self.by_name.remove(namespace);
            }
        }
    }
}

struct RaftCompactionTracker {
    last_snapshot_index: u64,
    bytes_at_last_snapshot: u64,
    last_snapshot_bytes: u64,
    next_retry_at: Option<Instant>,
}

/// What durable writes spent waiting for an object's gate and in `DataLog::append` /
/// `append_batch` (in Raft mode, the whole replicated commit), summed since start.
/// Writes enqueued to the log without waiting (`append_enqueue`, `append_enqueue_prefixed`,
/// `append_batch_enqueue`: the local group-commit path and a same-object burst) count their
/// gate wait and are not in `commits` or `commit_ns`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct DurableTiming {
    /// Counts waits as they enter the gate, including a wait still in progress.
    pub gate_waits: u64,
    pub gate_wait_ns: u64,
    pub commits: u64,
    pub commit_ns: u64,
}

#[derive(Default)]
struct DurableTimingCounters {
    gate_waits: AtomicU64,
    gate_wait_ns: AtomicU64,
    commits: AtomicU64,
    commit_ns: AtomicU64,
}

/// The keys that sign job grants and the audience a grant must name for this node.
struct GrantCheck {
    verifier: DataGrantVerifier,
    audience: String,
}

/// Presentations and requests refused under a grant since start.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct GrantRefusals {
    /// The grant was past its `not_after_unix_ms`.
    pub expired: u64,
    /// The grant was below its job's fence.
    pub fenced: u64,
}

#[derive(Debug)]
pub(crate) enum WalApplyError {
    Decode(DataError),
    Rejected(DataError),
    Storage(DataError),
}

impl From<DataError> for WalApplyError {
    fn from(err: DataError) -> Self {
        // The reader (including CreateOrOpenReq) uses both variants for malformed fields.
        // Decoding an inline StoredValue can also write it to the local blob store.
        match err {
            DataError::InvalidFrame(_) | DataError::InvalidArgument(_) => Self::Decode(err),
            other => Self::Storage(other),
        }
    }
}

pub(crate) fn wal_decode_message(index: u64, err: &DataError) -> String {
    format!("cannot decode WAL index {index}: {err}")
}

pub(crate) enum SessionReplayMode<'a> {
    /// Replicated log (`DataRaftStateMachine` or replicated `sync_from_log`): every live session
    /// is present in the log or restored snapshot, so a `WAL_CMD_CREATE_OBJECT` or
    /// `WAL_CMD_LOCK_GRANT` referencing a missing or revoked session is deterministically
    /// rejected.
    Strict,
    /// Local WAL recovery from a continuous prefix: ordinary sessions are not logged, so an
    /// unattached ephemeral `CREATE` is recorded in `unattached` and swept on `start_serving()`.
    LocalTrackUnattached(&'a mut HashSet<u64>),
    /// Local WAL recovery after a compacted prefix without a snapshot: a compacted fenced `OPEN`
    /// may own a tail `CREATE` or `LOCK_GRANT`, so missing sessions are allowed without sweeping.
    LocalCompactedPrefix,
}

#[derive(Default)]
struct LocalRecovery {
    /// The restored snapshot's index, then the last record replayed in order after it.
    replayed_through: u64,
    unattached: HashSet<u64>,
}

#[derive(Default)]
struct ResyncState {
    epoch: u64,
    ambiguous_term: u64,
    snapshotless_reset_needed: bool,
}

/// Core multi-primitive data service.
pub struct DataService {
    cfg: DataServiceConfig,
    durable_timing: DurableTimingCounters,
    #[cfg(test)]
    before_burst_or_add_gate: OnceLock<Box<dyn Fn(u64, bool) + Send + Sync>>,
    #[cfg(test)]
    before_blocking_burst_gate: OnceLock<Box<dyn Fn(u64) + Send + Sync>>,
    #[cfg(test)]
    dispatched_add_streams: OnceLock<Mutex<Vec<u64>>>,
    log: Arc<dyn DataLog>,
    /// Only the Raft actor's private service has a local stop latch.
    pub(crate) actor_stop: Option<Arc<OnceLock<Stopped>>>,
    spiller: BlobSpiller,
    clock: Arc<dyn Clock>,
    catalog: RwLock<CatalogState>,
    sessions: Mutex<SessionTable>,
    reaper: Arc<ReaperRegistry>,
    /// Serializes session-removal paths (`close_session`, `tick_reaper` session expiry, and
    /// `SessionOpenFenced` / `admit_grant` epoch checks/revocations, which take `.write()`)
    /// against concurrent session-bound `CreateOrOpenObject`, `HeartbeatSession`, `LockAcquire`,
    /// `LockRenew`, and `LockRelease` (which take `.read()`). Always acquired outermost:
    /// `session_lifecycle_gate` -> `entry.durable_gate` (ascending `object_id` when multiple) ->
    /// `catalog` / `sessions` / `wal_create_mu` / lock inner mutexes -> `applied_index`.
    /// Never acquired during WAL replay (`apply_wal_command`) and always dropped before parking
    /// in `wait_until_retryable`.
    session_lifecycle_gate: RwLock<()>,
    /// Process-lifetime monotonic lower bound on `SessionTable::next_session_id` so a snapshot
    /// replacement during `recover_leadership` / `sync_from_log` / `restore_snapshot` never hands
    /// out a session ID that was already allocated in flight.
    min_next_session_id: AtomicU64,
    /// Process-lifetime monotonic allocator for unlogged local handles of remote `Global`
    /// objects (`>= REMOTE_ALIAS_ID_BASE`). Never reset on snapshot restore or leadership
    /// recovery so a stale remote alias handle can never collide with a newly created local
    /// object or a later remote alias.
    next_remote_alias_id: AtomicU64,
    /// Serializes lazy `WAL_CMD_SESSION_ID_FLOOR` block reservations on a local WAL so no
    /// ordinary session ID is returned before the floor covering it is durably committed.
    local_session_floor_gate: Mutex<()>,
    /// Set once when the node is given grant keys; from then on a `worker` peer needs a grant.
    grant_check: OnceLock<GrantCheck>,
    /// One cell per job with a presented grant, counted up whenever the job's fence rises.
    grant_fences: Mutex<HashMap<JobId, Arc<FenceCell>>>,
    /// Readers compare serving fences. Replacement owns the writer until its tail is applied.
    /// False after a failed replay over a replaced snapshot, until recovery completes.
    fences_ready: RwLock<bool>,
    /// Held shared by in-flight `WAL_CMD_SESSION_CLOSE` commits through catalog/lock removal so
    /// `settle_before` can wait for any session close ordered before a fence raise.
    session_close_gate: RwLock<()>,
    /// Number of in-flight `close_session` operations holding `session_close_gate`.
    pending_session_closes: AtomicUsize,
    grant_refused_expired: AtomicU64,
    grant_refused_fenced: AtomicU64,
    remote_regions: RemoteRegionPool,
    /// Unattached CREATEs on the current recovery base. None after serving starts or on Raft.
    local_recovery: Mutex<Option<LocalRecovery>>,
    /// Highest log index applied to this service (snapshot recovery and Raft takeover sync).
    applied_index: Arc<Mutex<u64>>,
    apply_queues: Arc<ApplyQueues>,
    /// Highest Raft leader term for which this `DataService` has linearized and synced
    /// state from `self.log` (`0` when not yet synced as leader or when using local WAL).
    synced_leader_term: AtomicU64,
    // A following follower sync must finish even a recovery abandoned by a former leader.
    force_sync_pending: AtomicBool,
    /// Leaf lock serializing invalidation and same-term recovery state transitions (`epoch`,
    /// `ambiguous_term`, `snapshotless_reset_needed`) without touching `ensure_leader_synced`'s
    /// single-atomic-load fast path. Never held across I/O or any other lock.
    resync_state: Mutex<ResyncState>,
    /// Serializes leader-takeover linearization + state sync across concurrent RPCs.
    failover_sync_mu: Mutex<()>,
    /// Tracks automatic Raft log compaction baseline and serializes background compactions.
    raft_compaction: Mutex<RaftCompactionTracker>,
    /// Active in-flight cancellable streams scoped by `(conn_id, stream_id)`.
    inflight_streams: Mutex<HashMap<(u64, u64), Arc<AtomicBool>, FastBuildHasher>>,
    /// Fast-path hint indicating whether any object with `durable_default == true` exists.
    any_durable_default: AtomicBool,
    /// Set once `start_serving` finishes local recovery (always `true` on replicated logs).
    serving_ready: AtomicBool,
    shutdown: AtomicBool,
}

impl Drop for DataService {
    fn drop(&mut self) {
        self.discard_final_applies();
    }
}

impl DataService {
    /// Open or initialize a [`DataService`], restoring any compacted state snapshot and replaying
    /// all committed tail records from `log`.
    /// For a node running [`DataRaftStateMachine`], bind its log with [`RaftDataLog::from_node`].
    /// The generic adapter cannot report a stopped state machine.
    pub fn open(
        cfg: DataServiceConfig,
        log: Arc<dyn DataLog>,
        blob_store: Arc<dyn BlobStore>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, DataError> {
        let spiller = BlobSpiller::new(blob_store, cfg.blob_spill_threshold);
        let remote_regions = RemoteRegionPool::new_with_tls(
            cfg.remote_regions.clone(),
            cfg.blackout_failure_threshold,
            cfg.peer_tls_config.clone(),
            cfg.peer_tls_server_name.clone(),
        );
        let initial_snap_index = log.compaction_status().map_or(0, |(_, snap, _)| snap);
        let is_replicated = log.is_replicated();

        let svc = Self {
            cfg,
            durable_timing: DurableTimingCounters::default(),
            #[cfg(test)]
            before_burst_or_add_gate: OnceLock::new(),
            #[cfg(test)]
            before_blocking_burst_gate: OnceLock::new(),
            #[cfg(test)]
            dispatched_add_streams: OnceLock::new(),
            local_recovery: Mutex::new((!is_replicated).then(LocalRecovery::default)),
            log,
            actor_stop: None,
            spiller,
            clock,
            catalog: RwLock::new(CatalogState {
                next_object_id: 1,
                by_id: HashMap::with_hasher(FastBuildHasher::new()),
                by_name: HashMap::with_hasher(FastBuildHasher::new()),
            }),
            sessions: Mutex::new(SessionTable::new()),
            reaper: Arc::new(ReaperRegistry::new()),
            session_lifecycle_gate: RwLock::new(()),
            min_next_session_id: AtomicU64::new(1),
            next_remote_alias_id: AtomicU64::new(REMOTE_ALIAS_ID_BASE),
            local_session_floor_gate: Mutex::new(()),
            grant_check: OnceLock::new(),
            grant_fences: Mutex::new(HashMap::new()),
            fences_ready: RwLock::new(true),
            session_close_gate: RwLock::new(()),
            pending_session_closes: AtomicUsize::new(0),
            grant_refused_expired: AtomicU64::new(0),
            grant_refused_fenced: AtomicU64::new(0),
            remote_regions,
            applied_index: Arc::new(Mutex::new(0)),
            apply_queues: Arc::default(),
            synced_leader_term: AtomicU64::new(0),
            force_sync_pending: AtomicBool::new(false),
            resync_state: Mutex::new(ResyncState::default()),
            failover_sync_mu: Mutex::new(()),
            raft_compaction: Mutex::new(RaftCompactionTracker {
                last_snapshot_index: initial_snap_index,
                bytes_at_last_snapshot: 0,
                last_snapshot_bytes: 0,
                next_retry_at: None,
            }),
            inflight_streams: Mutex::new(HashMap::with_hasher(FastBuildHasher::new())),
            any_durable_default: AtomicBool::new(false),
            serving_ready: AtomicBool::new(is_replicated),
            shutdown: AtomicBool::new(false),
        };

        // If opening on a Raft leader, attempt a linearizable ReadIndex barrier first so
        // `state_snapshot()` and `replay_from()` see every entry committed in prior terms.
        let mut linearized_term = 0u64;
        if svc.log.is_replicated() && svc.log.is_leader() {
            let term = svc.log.leader_term().0;
            match svc.log.linearize_barrier() {
                Ok(_) => {
                    linearized_term = term;
                }
                Err(DataError::NotLeader { .. }) => {}
                Err(err) => return Err(err),
            }
        }

        svc.sync_from_log_inner(true)?;
        if linearized_term != 0 && svc.log.leader_term().0 == linearized_term && svc.log.is_leader()
        {
            svc.synced_leader_term
                .store(linearized_term, Ordering::Release);
        }

        Ok(svc)
    }

    /// Finish local recovery before accepting requests, after any snapshot restore and replay.
    pub fn start_serving(&self) -> Result<(), DataError> {
        let mut recovery = self
            .local_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(base) = recovery.as_mut() {
            while let Some(&id) = base.unattached.iter().next() {
                if let Ok(entry) = self.lookup_object_unchecked(id) {
                    self.delete_local_session_object(&entry)?;
                }
                base.unattached.remove(&id);
            }
            *recovery = None;
        }
        self.serving_ready.store(true, Ordering::Release);
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn not_serving_error(&self) -> DataError {
        DataError::InternalError(
            "service is not serving; call DataService::start_serving first".into(),
        )
    }

    /// Construct a [`DataService`] bound directly onto a [`RaftDataLog`].
    ///
    /// `RaftDataLog` handles quorum consensus and `InstallSnapshot` transfer natively.
    /// For a node running [`DataRaftStateMachine`], bind its log with [`RaftDataLog::from_node`].
    /// The generic adapter cannot report a stopped state machine.
    pub fn with_raft_log<L: ReplicatedLog + ?Sized + 'static>(
        cfg: DataServiceConfig,
        raft_log: Arc<RaftDataLog<L>>,
        blob_store: Arc<dyn BlobStore>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, DataError> {
        Self::open(cfg, raft_log, blob_store, clock)
    }

    /// Construct a [`DataService`] backed by a snapshot-capable
    /// [`RaftNode<DataRaftStateMachine>`] with an optional `NodeId -> client_addr` hint table.
    pub fn from_raft_node(
        cfg: DataServiceConfig,
        node: Arc<RaftNode<DataRaftStateMachine>>,
        peer_addrs: HashMap<NodeId, String>,
        blob_store: Arc<dyn BlobStore>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, DataError> {
        let raft_log = Arc::new(RaftDataLog::from_node(node).with_peer_addrs(peer_addrs));
        Self::with_raft_log(cfg, raft_log, blob_store, clock)
    }

    /// Construct a [`DataService`] backed by any generic [`ReplicatedLog`] implementation.
    /// For a node running [`DataRaftStateMachine`], bind its log with [`RaftDataLog::from_node`].
    /// The generic adapter has no state snapshot provider and cannot report a stopped state
    /// machine; the server binary always installs a snapshot provider via `from_node`.
    pub fn from_replicated_log<L: ReplicatedLog + ?Sized + 'static>(
        cfg: DataServiceConfig,
        log: Arc<L>,
        peer_addrs: HashMap<NodeId, String>,
        blob_store: Arc<dyn BlobStore>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, DataError> {
        let raft_log = Arc::new(RaftDataLog::new(log).with_peer_addrs(peer_addrs));
        Self::with_raft_log(cfg, raft_log, blob_store, clock)
    }

    /// Perform a linearizable consensus read barrier (`ReadIndex`) and synchronize this
    /// service's catalog and primitive state from the replicated log / Raft state machine.
    ///
    /// Returns the highest applied log index after synchronization.
    pub fn recover_leadership(&self) -> Result<u64, DataError> {
        let _sync_guard = self
            .failover_sync_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.recover_leadership_locked(self.log.leader_term().0)
    }

    fn invalidate_replicated_serving_state(&self, pre_applied: Option<u64>) {
        if !self.log.is_replicated() {
            return;
        }
        let term = self.log.leader_term().0;
        let advanced_before = pre_applied.is_some_and(|before| {
            !self.log.has_state_snapshot()
                && *self.applied_index.lock().unwrap_or_else(|e| e.into_inner()) > before
        });
        let mut st = self.resync_state.lock().unwrap_or_else(|e| e.into_inner());
        st.epoch = st.epoch.wrapping_add(1);
        st.ambiguous_term = term;
        if advanced_before {
            st.snapshotless_reset_needed = true;
        }
        self.force_sync_pending.store(true, Ordering::Release);
        self.synced_leader_term.store(0, Ordering::Release);
    }

    fn recover_leadership_locked(&self, term: u64) -> Result<u64, DataError> {
        let (epoch, same_term_ambiguous) = {
            let st = self.resync_state.lock().unwrap_or_else(|e| e.into_inner());
            (st.epoch, term != 0 && st.ambiguous_term == term)
        };
        let _barrier = if same_term_ambiguous {
            self.log.quorum_barrier()?
        } else {
            self.log.linearize_barrier()?
        };
        let applied = self.sync_from_log_inner(true)?;
        if self.log.is_replicated() && (self.log.leader_term().0 != term || !self.log.is_leader()) {
            return Err(self.leadership_error("leadership changed during synchronization"));
        }
        let mut st = self.resync_state.lock().unwrap_or_else(|e| e.into_inner());
        if st.epoch == epoch && !st.snapshotless_reset_needed {
            st.ambiguous_term = 0;
            self.synced_leader_term.store(term, Ordering::Release);
        }
        Ok(applied)
    }

    /// Synchronize this service's in-memory catalog and primitives from `self.log`'s latest
    /// state snapshot (if available) plus any newer committed log entries.
    pub fn sync_from_log(&self) -> Result<u64, DataError> {
        let _sync_guard = self
            .failover_sync_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !self.log.is_replicated() {
            return self.sync_from_log_inner(false);
        }
        if self.log.is_leader() {
            let term = self.log.leader_term().0;
            if term != 0 && self.synced_leader_term.load(Ordering::Acquire) == term {
                // A leader in sync has nothing to take from the log. The index it reports is
                // one its objects have reached: every write at or below it had a slot or a
                // gate when the index was read, and the walk waits for those.
                let reached = *self.applied_index.lock().unwrap_or_else(|e| e.into_inner());
                self.settle_catalog(false)?;
                return Ok(reached);
            }
            return self.recover_leadership_locked(term);
        }
        self.sync_follower_locked()
    }

    fn sync_from_log_as_follower(&self) -> Result<(), DataError> {
        let _sync_guard = self
            .failover_sync_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.log.is_leader() {
            return self.ensure_leader_synced_locked().map(drop);
        }
        self.sync_follower_locked().map(drop)
    }

    fn sync_follower_locked(&self) -> Result<u64, DataError> {
        let prior = self.synced_leader_term.swap(0, Ordering::AcqRel);
        self.sync_from_log_inner(prior != 0 || self.force_sync_pending.load(Ordering::Acquire))
            .inspect_err(|_| {
                // The next follower read must retry the replacement even at the same index.
                self.synced_leader_term.store(prior, Ordering::Release);
            })
    }

    fn settle_catalog(&self, replacing: bool) -> Result<(), DataError> {
        let entries = {
            // A create that checked its admitted term must finish publishing before this walk.
            let _catalog = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            self.apply_queues.live_entries()
        };
        let snapshotless_reset = self
            .resync_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshotless_reset_needed;
        let retire = replacing && (self.log.has_state_snapshot() || snapshotless_reset);
        for entry in entries {
            let _gate = entry.durable_gate.lock().unwrap_or_else(|e| e.into_inner());
            if retire {
                entry.retire_resynced();
            }
            entry.pending_applies.wait_empty(self)?;
        }
        Ok(())
    }

    fn sync_from_log_inner(&self, force_snapshot_replace: bool) -> Result<u64, DataError> {
        let (epoch, snapshotless_reset) = {
            let st = self.resync_state.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.epoch,
                force_snapshot_replace && self.log.is_replicated() && st.snapshotless_reset_needed,
            )
        };
        if force_snapshot_replace && self.log.is_replicated() {
            self.force_sync_pending.store(true, Ordering::Release);
            self.synced_leader_term.store(0, Ordering::Release);
            self.settle_catalog(true)?;
        }
        let mut ready = self.fences_ready.write().unwrap_or_else(|e| e.into_inner());
        let mut recovery = self
            .local_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut applied_guard = self.applied_index.lock().unwrap_or_else(|e| e.into_inner());
        let mut max_applied = *applied_guard;

        if let Some((snap_idx, snap_bytes)) = self.log.state_snapshot()? {
            if force_snapshot_replace || !*ready || snap_idx > max_applied {
                let (restored_idx, _restored_term) =
                    self.restore_snapshot_unlocked(&snap_bytes, recovery.as_mut())?;
                *ready = false;
                max_applied = restored_idx.max(snap_idx);
                *applied_guard = max_applied;
            }
        } else if snapshotless_reset {
            self.reset_serving_state_unlocked(recovery.as_mut());
            *ready = false;
            max_applied = 0;
            *applied_guard = 0;
        }

        let start_from = max_applied.saturating_add(1);
        let entries = self.log.replay_from(start_from)?;
        // A compacted prefix can contain the fenced OPEN that owns a CREATE in this tail.
        let mut base = recovery.as_mut().filter(|base| {
            entries
                .first()
                .is_some_and(|entry| entry.index == base.replayed_through.saturating_add(1))
        });
        for entry in entries {
            if entry.index <= max_applied {
                continue;
            }
            let replay_mode = if self.log.is_replicated() {
                SessionReplayMode::Strict
            } else if let Some(b) = base.as_mut() {
                SessionReplayMode::LocalTrackUnattached(&mut b.unattached)
            } else {
                SessionReplayMode::LocalCompactedPrefix
            };
            match self.apply_wal_command_at(entry.index, &entry.payload, None, replay_mode) {
                Ok(()) | Err(WalApplyError::Rejected(_)) => {}
                Err(WalApplyError::Decode(err)) => {
                    if let Some(base) = base {
                        base.replayed_through = max_applied;
                    }
                    *applied_guard = max_applied;
                    return Err(DataError::InvalidFrame(wal_decode_message(
                        entry.index,
                        &err,
                    )));
                }
                Err(WalApplyError::Storage(err)) => {
                    if let Some(base) = base {
                        base.replayed_through = max_applied;
                    }
                    *applied_guard = max_applied;
                    return Err(err);
                }
            }
            max_applied = entry.index;
        }
        if let Some(base) = base {
            base.replayed_through = max_applied;
        }
        *applied_guard = max_applied;
        *ready = true;
        {
            let mut st = self.resync_state.lock().unwrap_or_else(|e| e.into_inner());
            if st.epoch == epoch && (!st.snapshotless_reset_needed || snapshotless_reset) {
                self.force_sync_pending.store(false, Ordering::Release);
                if snapshotless_reset {
                    st.snapshotless_reset_needed = false;
                }
            }
        }
        Ok(max_applied)
    }

    /// Fast-path leader term check: on single-node local WAL or steady-state Raft leadership
    /// costs a single atomic load; on leadership takeover into a strictly higher Raft term,
    /// linearizes via `ReadIndex` and restores the authoritative committed snapshot once.
    fn ensure_leader_synced(&self) -> Result<u64, DataError> {
        if !self.log.is_replicated() {
            return Ok(0);
        }
        self.log.check_leader()?;
        let term = self.log.leader_term().0;
        if term != 0 && self.synced_leader_term.load(Ordering::Acquire) == term {
            return Ok(term);
        }
        let _sync_guard = self
            .failover_sync_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.ensure_leader_synced_locked()
    }

    fn ensure_leader_synced_locked(&self) -> Result<u64, DataError> {
        let term = self.log.leader_term().0;
        if term != 0 && self.synced_leader_term.load(Ordering::Acquire) == term {
            return Ok(term);
        }
        if !self.log.is_leader() {
            return Err(self.leadership_error("leadership changed during synchronization"));
        }
        self.recover_leadership_locked(term).map(|_| term)
    }

    fn term_stands(&self, term: u64, answer: &Result<(), DataError>) -> bool {
        // These two statuses can depend on object state. A same-term recovery preserves them,
        // but an election can invalidate them.
        let validation = matches!(
            answer,
            Err(DataError::InvalidArgument(_) | DataError::InvalidFrame(_))
        );
        term == 0
            || (self.log.leader_term().0 == term
                && (validation || self.synced_leader_term.load(Ordering::Acquire) == term))
    }

    /// A zero term requires only the barrier. A catalog answer also needs its admission term.
    fn confirm_local_answer(
        &self,
        term: u64,
        answer: &Result<(), DataError>,
        unlogged_effect: bool,
    ) -> Result<(), DataError> {
        let confirmation = self.log.linearize_barrier().and_then(|_| {
            if self.term_stands(term, answer) {
                Ok(())
            } else {
                Err(self.leadership_error("admission term no longer stands"))
            }
        });
        confirmation.map_err(|err| {
            if unlogged_effect {
                DataError::Timeout(format!("could not confirm the unlogged change: {err}"))
            } else {
                err
            }
        })
    }

    fn leadership_error(&self, msg: &str) -> DataError {
        let leader_addr = match self.log.check_leader() {
            Err(DataError::NotLeader { leader_addr, .. }) => leader_addr,
            _ => String::new(),
        };
        DataError::NotLeader {
            leader_addr,
            msg: msg.into(),
        }
    }

    /// Construct an in-memory single-node [`DataService`] (convenient for unit tests).
    pub fn in_memory() -> Self {
        let svc = Self::open(
            DataServiceConfig::default(),
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("in-memory DataService init cannot fail");
        svc.start_serving()
            .expect("in-memory DataService start_serving cannot fail");
        svc
    }

    pub fn config(&self) -> &DataServiceConfig {
        &self.cfg
    }

    pub fn log(&self) -> &Arc<dyn DataLog> {
        &self.log
    }

    pub fn spiller(&self) -> &BlobSpiller {
        &self.spiller
    }

    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    pub fn has_remote_regions(&self) -> bool {
        !self.remote_regions.is_empty()
    }

    /// Test rendezvous with a consumer sleeping in a queue long poll.
    #[doc(hidden)]
    pub fn queue_has_waiters(&self, object_id: u64) -> bool {
        self.lookup_object_unchecked(object_id)
            .is_ok_and(|e| matches!(&e.body, PrimitiveBody::Queue(q) if q.has_waiters()))
    }

    /// Snapshot a dictionary's derived `DictScan` ordered-index stats for testing and diagnostics.
    #[doc(hidden)]
    pub fn dict_scan_index_stats(&self, object_id: u64) -> Option<DictScanIndexStats> {
        let entry = self
            .lookup_object_kind(Caller::None, object_id, ObjectKind::Dict, Opcode::DictScan)
            .ok()?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            return None;
        };
        Some(dict.scan_index_stats())
    }

    /// Return the current observed [`RegionHealth`] for a configured remote peer region.
    pub fn remote_region_health(&self, region: &str) -> Option<RegionHealth> {
        self.remote_regions.region_health(region)
    }

    /// Explicitly set the [`RegionHealth`] of a configured remote peer region (for control-plane
    /// blackout notifications or fault-injection tests).
    pub fn set_remote_region_health(&self, region: &str, health: RegionHealth) {
        self.remote_regions.set_region_health(region, health);
    }

    /// Actively probe a configured remote peer region via `Ping`, updating its [`RegionHealth`]
    /// (`Healthy -> Degraded -> Blackout` on consecutive failures; `Blackout`/`Degraded ->
    /// Recovering` once reachable again).
    pub fn probe_remote_region(&self, region: &str) -> Result<RegionHealth, DataError> {
        self.remote_regions.probe_region(region)
    }

    /// The highest fence recorded for `job_id`, if any.
    pub fn highest_fence(&self, job_id: JobId) -> Option<JobFence> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .highest_fence(job_id)
    }

    pub fn grant_refusals(&self) -> GrantRefusals {
        GrantRefusals {
            expired: self.grant_refused_expired.load(Ordering::Relaxed),
            fenced: self.grant_refused_fenced.load(Ordering::Relaxed),
        }
    }

    /// Return all currently live spilled [`BlobId`] roots referenced across all objects in this
    /// service (GC seam for `rvisor-blob` mark-and-sweep).
    pub fn live_blob_roots(&self) -> Vec<BlobId> {
        let entries: Vec<Arc<ObjectEntry>> = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.by_id.values().cloned().collect()
        };
        let mut roots = HashSet::new();
        for entry in entries {
            entry.collect_live_blobs(&mut roots);
        }
        roots.into_iter().collect()
    }

    /// The `limit` smallest of [`Self::live_blob_roots`] above `after`, ascending, and whether
    /// none remain past them.
    pub fn blob_roots_page(&self, after: BlobId, limit: usize) -> (Vec<BlobId>, bool) {
        let mut ids = self.live_blob_roots();
        ids.retain(|id| *id > after);
        let done = ids.len() <= limit;
        if !done {
            ids.select_nth_unstable(limit);
            ids.truncate(limit);
        }
        ids.sort_unstable();
        (ids, done)
    }

    /// Returns `true` if dispatching `(opcode, flags, req_payload)` may block or perform slow
    /// disk/network I/O (so the server MUST flush any buffered pipelined responses beforehand).
    pub fn may_block_or_slow_op(&self, opcode: Opcode, flags: u16, req_payload: &[u8]) -> bool {
        if (flags & FLAG_DURABLE) != 0
            || (self.log.is_replicated()
                && (is_replicated_mutating_opcode(opcode)
                    || is_replicated_read_opcode(opcode) && (flags & FLAG_STALE_OK) == 0))
        {
            return true;
        }
        match opcode {
            Opcode::RingFetch
            | Opcode::QueueGet
            | Opcode::LockAcquire
            | Opcode::LockRelease
            | Opcode::LockRenew
            | Opcode::LockCheck
            | Opcode::FutureResolve
            | Opcode::FutureAwait
            | Opcode::FutureSubscribe
            | Opcode::FutureAckNotification
            | Opcode::CreateOrOpenObject
            | Opcode::DeleteObject
            | Opcode::SyncDictDelta
            | Opcode::SyncCounterDelta
            // These write the WAL whatever the flags, or pass over the whole catalog.
            | Opcode::SessionOpenFenced
            | Opcode::CloseSession
            | Opcode::ListObjects
            // A page may build an index and read spilled bodies from the blob store.
            | Opcode::QueuePeek
            | Opcode::DictScan => return true,
            // Their payloads do not start with an object id.
            Opcode::Hello
            | Opcode::Ping
            | Opcode::OpenSession
            | Opcode::HeartbeatSession
            | Opcode::OpenObject
            | Opcode::ObjectScan
            | Opcode::GrantPresent
            | Opcode::CancelStream
            | Opcode::BlobRoots => return false,
            _ => {}
        }
        // Check Global remote-region forwarding or durable-default object writes ONLY when those
        // features are active on this service (zero lock overhead on non-durable single-region hot
        // paths!).
        let has_remotes = self.has_remote_regions();
        let has_durable_default = self.any_durable_default.load(Ordering::Relaxed);
        if !has_remotes && !has_durable_default {
            return false;
        }
        if req_payload.len() < 8 {
            return false;
        }
        let object_id = u64::from_le_bytes(req_payload[0..8].try_into().unwrap());
        let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = cat.by_id.get(&object_id) else {
            return false;
        };
        if has_remotes && entry.is_remote_global(&self.cfg.region_name) {
            let stale_ok = (flags & FLAG_STALE_OK) != 0;
            let is_cacheable_read = matches!(
                opcode,
                Opcode::DictGet | Opcode::DictKeys | Opcode::DictLen | Opcode::CounterGet
            );
            if !(stale_ok && is_cacheable_read) {
                return true;
            }
        }
        entry.meta.durable_default
            && matches!(
                opcode,
                Opcode::RingAppend
                    | Opcode::QueuePut
                    | Opcode::QueueAck
                    | Opcode::DictPut
                    | Opcode::DictDelete
                    | Opcode::DictCas
                    | Opcode::DictTx
                    | Opcode::DictClear
                    | Opcode::CounterAdd
                    | Opcode::CounterSet
                    | Opcode::CounterCas
            )
    }

    /// Signal graceful shutdown and wake all blocked long-poll waiters.
    pub fn signal_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        for entry in self.apply_queues.live_entries() {
            entry.pending_applies.stop_waits();
            entry.close_and_wake();
        }
        for queue in self.apply_queues.queues() {
            queue.stop_waits();
        }
    }

    pub(crate) fn discard_final_applies(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        for entry in self.apply_queues.live_entries() {
            entry.pending_applies.discard(self.log.as_ref());
        }
        for q in self.apply_queues.queues() {
            q.discard(self.log.as_ref());
        }
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    /// Persist `WAL_CMD_DELETE_OBJECT` if `entry` has been logged to the WAL (prevents reaped or
    /// deleted durable objects from resurrecting after crash/restart).
    fn persist_delete_if_logged(&self, entry: &ObjectEntry) -> Result<bool, DataError> {
        if entry.is_remote_global(&self.cfg.region_name) {
            return Ok(false);
        }
        let _gate = self.durable_gate_for_delete(entry)?;
        entry.pending_applies.wait_empty(self)?;
        let logged = *entry
            .wal_create_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let must_log_delete = logged
            || (self.log.is_replicated() && entry.create_append_timed_out.load(Ordering::Acquire));
        if must_log_delete {
            let mut w = BinWriter::with_capacity(16);
            w.write_u8(WAL_CMD_DELETE_OBJECT);
            w.write_u64(entry.meta.object_id);
            if let Err(err) = self.commit_wal_bytes(w.as_slice()) {
                if err.outcome_unknown() {
                    entry.retire_if_live(Retirement::DeleteUnconfirmed);
                }
                return Err(err);
            }
            entry.retire_confirmed_deleted();
        }
        Ok(must_log_delete)
    }

    /// Trigger automatic Raft log compaction when applied log bytes or entries since the last
    /// snapshot exceed `cfg.raft_compact_bytes` / `cfg.raft_compact_entries`.
    ///
    /// Safe to invoke on both Raft leaders and followers without holding any `DataService` object
    /// or catalog locks. Returns `true` if a compaction succeeded.
    pub fn maybe_compact_raft_log(&self) -> bool {
        if self.cfg.raft_compact_bytes == 0
            || self.cfg.raft_max_snapshot_bytes == 0
            || !self.log.is_replicated()
            || self.is_shutdown()
        {
            return false;
        }
        let Some((applied_index, snapshot_index, applied_bytes)) = self.log.compaction_status()
        else {
            return false;
        };
        if applied_index <= snapshot_index {
            return false;
        }

        let Ok(mut tracker) = self.raft_compaction.try_lock() else {
            return false;
        };

        if snapshot_index > tracker.last_snapshot_index {
            tracker.last_snapshot_index = snapshot_index;
            tracker.bytes_at_last_snapshot = applied_bytes;
            tracker.next_retry_at = None;
        }

        if let Some(retry_at) = tracker.next_retry_at
            && Instant::now() < retry_at
        {
            return false;
        }

        let uncompacted_entries = applied_index.saturating_sub(snapshot_index);
        let uncompacted_bytes = applied_bytes.saturating_sub(tracker.bytes_at_last_snapshot);

        let max_snapshot_bytes = self
            .cfg
            .raft_max_snapshot_bytes
            .min(rvisor_infra_log::raft::MAX_TOTAL_SNAPSHOT_BYTES as u64);
        let effective_compact_bytes = effective_raft_compact_bytes(
            self.cfg.raft_compact_bytes,
            tracker.last_snapshot_bytes,
            max_snapshot_bytes,
        );

        let bytes_exceeded = uncompacted_bytes >= effective_compact_bytes;
        let entries_exceeded = self.cfg.raft_compact_entries > 0
            && uncompacted_entries >= self.cfg.raft_compact_entries;

        if !bytes_exceeded && !entries_exceeded {
            return false;
        }

        let mut target = applied_index.saturating_sub(self.cfg.raft_compact_trailing_entries);
        if target <= snapshot_index {
            if bytes_exceeded {
                target = applied_index;
            } else {
                return false;
            }
        }
        let target = target.min(applied_index);
        if target <= snapshot_index {
            return false;
        }

        // Pre-check estimated snapshot size before invoking `compact_up_to()`: `RaftNode` runs
        // `encode_snapshot()` synchronously on the Raft event loop thread, so calling it when
        // live state exceeds `raft_max_snapshot_bytes` (clamped to `MAX_TOTAL_SNAPSHOT_BYTES`)
        // stalls heartbeats/elections and spikes RSS.
        let est_snapshot_bytes = self.log.estimated_snapshot_bytes();
        let max_snapshot_ceiling = effective_raft_snapshot_ceiling(max_snapshot_bytes);
        if let Some(est) = est_snapshot_bytes
            && est > max_snapshot_ceiling
        {
            tracker.next_retry_at = Some(Instant::now() + RAFT_COMPACT_OVERSIZED_PRECHECK_BACKOFF);
            return false;
        }

        match self.log.compact_up_to(target) {
            Ok(()) => {
                let (new_snap, new_bytes) = self
                    .log
                    .compaction_status()
                    .map_or((target, applied_bytes), |(_, s, b)| (s, b));
                tracker.last_snapshot_index = new_snap.max(target);
                tracker.bytes_at_last_snapshot = applied_bytes.min(new_bytes);
                if let Some(est) = est_snapshot_bytes {
                    tracker.last_snapshot_bytes = est;
                }
                tracker.next_retry_at = None;
                true
            }
            Err(DataError::Draining(_)) => {
                tracker.next_retry_at = Some(Instant::now() + Duration::from_secs(1));
                false
            }
            Err(DataError::InternalError(ref msg))
                if msg.contains("MAX_SNAPSHOT_BYTES")
                    || msg.contains("MAX_TOTAL_SNAPSHOT_BYTES") =>
            {
                tracker.next_retry_at = Some(Instant::now() + RAFT_COMPACT_OVERSIZED_ERR_BACKOFF);
                false
            }
            Err(_) => {
                tracker.next_retry_at = Some(Instant::now() + Duration::from_millis(250));
                false
            }
        }
    }

    /// Periodic maintenance tick: expire local async ring waiters, run automatic Raft log
    /// compaction (leaders and followers), plus leader-only session + ephemeral object expiry,
    /// queue visibility timeouts, and lock TTL leases.
    pub fn tick_reaper(&self) {
        self.apply_queues.poll();
        // Reap local async ring long-poll waiters and idle derived dict scan indexes on every
        // node regardless of Raft leadership: `FLAG_STALE_OK` `RingFetch` / `DictScan` calls run
        // on followers too, and both touch only node-local derived state (no WAL writes).
        let local_entries = self.reaper.snapshot_local();
        if !local_entries.is_empty() {
            let mut now_inst: Option<Instant> = None;
            let mut now_ms_local: Option<u64> = None;
            let idle_ms = self.cfg.dict_scan_index_idle_ms;
            self.reaper
                .visit_count
                .fetch_add(local_entries.len() as u64, Ordering::Relaxed);
            for entry in local_entries {
                match &entry.body {
                    PrimitiveBody::Ring(r) => {
                        let now = *now_inst.get_or_insert_with(Instant::now);
                        if !r.reap_async_waiters_check(now) {
                            self.reaper.unregister_local_if_idle(&entry);
                        }
                    }
                    PrimitiveBody::Dict(d) => {
                        let now_ms = *now_ms_local.get_or_insert_with(|| self.clock.now_ms());
                        d.drop_index_if_idle(now_ms, idle_ms);
                        if !d.has_scan_index() {
                            self.reaper.unregister_local_if_idle(&entry);
                        }
                    }
                    _ => {
                        self.reaper.unregister_local_if_idle(&entry);
                    }
                }
            }
        }

        // Automatic Raft log compaction runs on BOTH leaders and followers before the
        // leader-only session/TTL reaping gate, without holding any DataService object or
        // catalog locks.
        self.maybe_compact_raft_log();

        // Only a Raft leader that has synced its term reaps replicated state: until then its
        // local session expiries and object set may predate committed heartbeats.
        let term = if !self.log.is_replicated() {
            0
        } else if !self.log.is_leader() {
            return;
        } else if let Ok(term) = self.ensure_leader_synced() {
            term
        } else {
            return;
        };
        let _admitted = AdmittedTerm::enter(term);
        let now_ms = self.clock.now_ms();

        // 1. Reap expired sessions and their ephemeral objects.
        let expired = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .expired_ids(now_ms);
        for sid in expired {
            let _ = self.expire_session_if_due(sid, now_ms);
        }

        // 2. Reap expired standalone ephemeral objects (`standalone_expires_at_ms <= now_ms`)
        //    before ticking leader bodies so expired standalone queues/locks are not ticked.
        let expired_standalone = self.reaper.pop_expired_standalone(now_ms);
        for (oid, key) in expired_standalone {
            let Ok(entry) = self.lookup_object_unchecked(oid) else {
                continue;
            };
            if entry.reaper_key != key {
                continue;
            }
            self.reaper.visit_count.fetch_add(1, Ordering::Relaxed);
            if self.persist_delete_if_logged(&entry).is_err() {
                // A predecessor can outlast this tick's gate wait. Keep the expiry for retry
                // only if this exact entry is still in the catalog.
                let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
                if cat.by_id.get(&oid).is_some_and(|e| Arc::ptr_eq(e, &entry)) {
                    self.reaper.register_standalone(&entry);
                }
                continue;
            }
            let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
            if cat.by_id.get(&oid).is_some_and(|e| Arc::ptr_eq(e, &entry)) {
                entry.retire_deleted();
                cat.by_id.remove(&oid);
                self.reaper.retire(&entry);
                drop(cat);
                entry.close_and_wake();
            }
        }

        // 3. Tick registered queues and locks without holding the catalog or registry lock.
        let leader_entries = self.reaper.snapshot_leader();
        if !leader_entries.is_empty() {
            self.reaper
                .visit_count
                .fetch_add(leader_entries.len() as u64, Ordering::Relaxed);
            for entry in leader_entries {
                match &entry.body {
                    PrimitiveBody::Queue(q) => {
                        let (_, mut still_needs, has_pending_expired) = q.tick_and_check(now_ms);
                        if has_pending_expired {
                            self.flush_queue_expired_seqs(&entry, q);
                            still_needs = q.needs_tick();
                        }
                        if !still_needs {
                            self.reaper.unregister_leader_if_idle(&entry);
                        }
                    }
                    PrimitiveBody::Lock(l) => {
                        let (_, still_needs) = l.tick_and_check(now_ms);
                        if !still_needs {
                            self.reaper.unregister_leader_if_idle(&entry);
                        }
                    }
                    _ => {
                        self.reaper.unregister_leader_if_idle(&entry);
                    }
                }
            }
        }
    }

    /// Cumulative number of objects visited by [`Self::tick_reaper`] (local + leader body ticks
    /// plus expired standalone object removals). Intended for idle-tick tests.
    #[doc(hidden)]
    pub fn reaper_visit_count(&self) -> u64 {
        self.reaper.visit_count.load(Ordering::Relaxed)
    }

    /// Compare what a full-catalog pass would need to tick against [`ReaperRegistry`], and each
    /// entry's registered state against its presence there. Intended for invariant tests, which
    /// call it with no operation in flight.
    #[doc(hidden)]
    pub fn reaper_verify_coverage(&self) -> ReaperCoverageReport {
        let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
        let needs: Vec<(&Arc<ObjectEntry>, bool, bool)> = cat
            .by_id
            .values()
            .map(|e| (e, e.needs_local_tick(), e.needs_leader_tick()))
            .collect();
        let local_g = self.reaper.local.lock().unwrap_or_else(|e| e.into_inner());
        let leader_g = self.reaper.leader.lock().unwrap_or_else(|e| e.into_inner());
        let standalone_g = self
            .reaper
            .standalone
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let mut rep = ReaperCoverageReport {
            registered_local: local_g.len(),
            registered_leader: leader_g.len(),
            registered_standalone: standalone_g.len(),
            ..ReaperCoverageReport::default()
        };
        for (entry, needs_local, needs_leader) in needs {
            let oid = entry.meta.object_id;
            let in_local = local_g.contains_key(&entry.reaper_key);
            let in_leader = leader_g.contains_key(&entry.reaper_key);
            if needs_local {
                rep.full_scan_local += 1;
                if !in_local {
                    rep.missing_local.push(oid);
                }
            }
            if needs_leader {
                rep.full_scan_leader += 1;
                if !in_leader {
                    rep.missing_leader.push(oid);
                }
            }
            if let Some(exp) = entry.meta.standalone_expires_at_ms {
                rep.full_scan_standalone += 1;
                if !standalone_g.contains(&(exp, oid, entry.reaper_key)) {
                    rep.missing_standalone.push((exp, oid));
                }
            }
            if entry.reaper_registered() != (in_local || in_leader) {
                rep.inconsistent.push(oid);
            }
        }
        rep
    }

    /// Push dirty regional CRDT deltas (`Dict` LWW-Element-Map and `Counter` PN-Counter) to all
    /// configured remote regional leaders without losing concurrent local updates, while driving
    /// per-region health transitions (`Healthy -> Degraded -> Blackout -> Recovering -> Healthy`)
    /// and full CRDT anti-entropy convergence for recovering peers.
    pub fn sync_cross_region_once(&self) -> usize {
        if self.remote_regions.is_empty() {
            return 0;
        }
        let peers = self.remote_regions.region_names();

        // Phase 1: Probe any `Blackout` peers to detect recovery (`Blackout -> Recovering`).
        let mut active_peers: Vec<String> = Vec::with_capacity(peers.len());
        let mut recovering_peers: HashSet<String> = HashSet::new();
        let mut any_blackout = false;
        for region in &peers {
            match self.remote_regions.region_health(region) {
                Some(RegionHealth::Blackout) => {
                    if self.remote_regions.probe_region(region).is_ok() {
                        active_peers.push(region.clone());
                        recovering_peers.insert(region.clone());
                    } else {
                        any_blackout = true;
                    }
                }
                Some(RegionHealth::Recovering) => {
                    active_peers.push(region.clone());
                    recovering_peers.insert(region.clone());
                }
                Some(_) => {
                    active_peers.push(region.clone());
                }
                None => {}
            }
        }

        let snapshot: Vec<Arc<ObjectEntry>> = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.by_id
                .values()
                .filter(|e| {
                    !e.meta.ephemeral
                        && e.meta.consistency == Consistency::Regional
                        && !self.creation_pending(e)
                        && matches!(e.body, PrimitiveBody::Dict(_) | PrimitiveBody::Counter(_))
                })
                .cloned()
                .collect()
        };

        let mut peer_had_sync: HashSet<String> = HashSet::new();
        let mut peer_failed: HashSet<String> = HashSet::new();
        let mut peer_unreachable: HashSet<String> = HashSet::new();
        let mut synced_ops = 0usize;
        // An object read across the apply of a parked write is left for the next round.
        let mut deferred = false;

        for entry in snapshot {
            let mut all_ok = !any_blackout;
            let mut send = |recovering: bool, to_region: &dyn Fn(&str) -> SyncSendOutcome| {
                for region in &active_peers {
                    if recovering_peers.contains(region) != recovering {
                        continue;
                    }
                    if peer_unreachable.contains(region) {
                        all_ok = false;
                        continue;
                    }
                    match to_region(region) {
                        SyncSendOutcome::Ok => {
                            peer_had_sync.insert(region.clone());
                            synced_ops += 1;
                        }
                        SyncSendOutcome::ConnectivityFailed => {
                            peer_had_sync.insert(region.clone());
                            all_ok = false;
                            peer_failed.insert(region.clone());
                            peer_unreachable.insert(region.clone());
                        }
                        SyncSendOutcome::PeerError => {
                            peer_had_sync.insert(region.clone());
                            all_ok = false;
                            peer_failed.insert(region.clone());
                        }
                        SyncSendOutcome::LocalFailed => {
                            all_ok = false;
                            peer_failed.insert(region.clone());
                        }
                    }
                }
            };
            match &entry.body {
                PrimitiveBody::Dict(dict) => {
                    // Dirty incremental deltas for steady-state (`Healthy` / `Degraded`) peers,
                    // and the full anti-entropy set for any `Recovering` peers.
                    let send_dict = |region: &str, deltas: &[DictDeltaEntry]| {
                        self.send_dict_deltas_batched(
                            region,
                            &entry.meta.namespace,
                            &entry.meta.name,
                            deltas,
                        )
                    };
                    let Some(dirty) =
                        self.apply_queues
                            .collect_deltas_for(&entry.pending_applies, || {
                                dict.has_dirty_deltas()
                                    .then(|| dict.export_dirty_deltas_with_gen(&self.spiller).ok())
                                    .flatten()
                                    .filter(|(_, deltas)| !deltas.is_empty())
                            })
                    else {
                        deferred = true;
                        continue;
                    };
                    let dirty_gen = dirty.map(|(gen_at_collect, deltas)| {
                        send(false, &|region| send_dict(region, &deltas));
                        gen_at_collect
                    });
                    if !recovering_peers.is_empty() {
                        let Some(full) = self
                            .apply_queues
                            .collect_deltas_for(&entry.pending_applies, || {
                                dict.export_deltas(true, false, &self.spiller).ok()
                            })
                        else {
                            deferred = true;
                            continue;
                        };
                        if let Some(deltas) = full.filter(|deltas| !deltas.is_empty()) {
                            send(true, &|region| send_dict(region, &deltas));
                        }
                    }
                    if all_ok && let Some(snap_gen) = dirty_gen {
                        dict.clear_dirty_up_to(snap_gen);
                    }
                }
                PrimitiveBody::Counter(counter) => {
                    let send_counter = |region: &str, slots: &[CounterDeltaSlot]| {
                        self.send_counter_deltas_batched(
                            region,
                            &entry.meta.namespace,
                            &entry.meta.name,
                            slots,
                        )
                    };
                    let Some(dirty) =
                        self.apply_queues
                            .collect_deltas_for(&entry.pending_applies, || {
                                counter
                                    .is_dirty()
                                    .then(|| counter.export_delta_with_gen())
                                    .filter(|(_, slots)| !slots.is_empty())
                            })
                    else {
                        deferred = true;
                        continue;
                    };
                    let dirty_gen = dirty.map(|(gen_at_collect, deltas)| {
                        send(false, &|region| send_counter(region, &deltas));
                        gen_at_collect
                    });
                    if !recovering_peers.is_empty() {
                        let Some(full) = self
                            .apply_queues
                            .collect_deltas_for(&entry.pending_applies, || {
                                counter.export_delta(false)
                            })
                        else {
                            deferred = true;
                            continue;
                        };
                        if !full.is_empty() {
                            send(true, &|region| send_counter(region, &full));
                        }
                    }
                    if all_ok && let Some(snap_gen) = dirty_gen {
                        counter.clear_dirty_up_to(snap_gen);
                    }
                }
                _ => {}
            }
        }

        // Phase 2: Probe any active peer that had no CRDT deltas to sync in this pass (or whose
        // sends only failed locally before reaching the peer) so blackout detection works even for
        // global-only, idle, or locally-failing regions.
        for region in &active_peers {
            if !peer_had_sync.contains(region) && self.remote_regions.probe_region(region).is_err()
            {
                peer_failed.insert(region.clone());
            }
        }

        // Phase 3: Promote `Recovering` (or `Degraded`) peers that completed this full sync pass
        // with zero failures back to `Healthy`.
        for region in &active_peers {
            // A recovering peer has not had the full set of a deferred object.
            if !peer_failed.contains(region) && !(deferred && recovering_peers.contains(region)) {
                self.remote_regions.complete_region_recovery(region);
            }
        }

        synced_ops
    }

    fn send_dict_deltas_batched(
        &self,
        region: &str,
        namespace: &str,
        name: &str,
        deltas: &[DictDeltaEntry],
    ) -> SyncSendOutcome {
        let max_frame = MAX_DATA_FRAME_LEN as usize;
        let multi_batch_limit = crate::log::MAX_WAL_RECORD_PAYLOAD.min(max_frame);
        let header_len = 16usize
            .saturating_add(namespace.len())
            .saturating_add(name.len());
        let mut any_sent = false;
        let mut start = 0;
        while start < deltas.len() {
            let first_len = header_len.saturating_add(
                25usize
                    .saturating_add(deltas[start].key.len())
                    .saturating_add(deltas[start].value.len()),
            );
            if first_len > max_frame {
                return if any_sent {
                    SyncSendOutcome::PeerError
                } else {
                    SyncSendOutcome::LocalFailed
                };
            }
            let mut batch_len = first_len;
            let mut end = start + 1;
            while end < deltas.len() {
                let next_len = batch_len.saturating_add(
                    25usize
                        .saturating_add(deltas[end].key.len())
                        .saturating_add(deltas[end].value.len()),
                );
                if next_len > multi_batch_limit {
                    break;
                }
                batch_len = next_len;
                end += 1;
            }
            match self.remote_regions.send_dict_delta(
                region,
                namespace,
                name,
                self.cfg.region_id,
                &deltas[start..end],
            ) {
                Ok(_) => any_sent = true,
                Err(err) if is_connectivity_error(&err) => {
                    return SyncSendOutcome::ConnectivityFailed;
                }
                Err(DataError::InvalidFrame(_)) if !any_sent => {
                    return SyncSendOutcome::LocalFailed;
                }
                Err(_) => return SyncSendOutcome::PeerError,
            }
            start = end;
        }
        SyncSendOutcome::Ok
    }

    fn send_counter_deltas_batched(
        &self,
        region: &str,
        namespace: &str,
        name: &str,
        slots: &[CounterDeltaSlot],
    ) -> SyncSendOutcome {
        let max_frame = MAX_DATA_FRAME_LEN as usize;
        let header_len = 16usize
            .saturating_add(namespace.len())
            .saturating_add(name.len());
        if header_len.saturating_add(20) > max_frame {
            return SyncSendOutcome::LocalFailed;
        }
        let multi_batch_limit = crate::log::MAX_WAL_RECORD_PAYLOAD.min(max_frame);
        let max_slots = ((multi_batch_limit.saturating_sub(header_len)) / 20).max(1);
        let mut any_sent = false;
        for chunk in slots.chunks(max_slots) {
            match self.remote_regions.send_counter_delta(
                region,
                namespace,
                name,
                self.cfg.region_id,
                chunk,
            ) {
                Ok(_) => any_sent = true,
                Err(err) if is_connectivity_error(&err) => {
                    return SyncSendOutcome::ConnectivityFailed;
                }
                Err(DataError::InvalidFrame(_)) if !any_sent => {
                    return SyncSendOutcome::LocalFailed;
                }
                Err(_) => return SyncSendOutcome::PeerError,
            }
        }
        SyncSendOutcome::Ok
    }

    fn inline_wal_values(&self) -> bool {
        self.log.is_replicated()
    }

    fn timed_gate_wait<T>(&self, lock: impl FnOnce() -> T) -> T {
        let started = self.cfg.time_durable_writes.then(Instant::now);
        let result = lock();
        if let Some(started) = started {
            self.durable_timing
                .gate_wait_ns
                .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        result
    }

    fn lock_gate<'a>(&self, entry: &'a ObjectEntry) -> MutexGuard<'a, DurableGate> {
        self.timed_gate_wait(|| entry.durable_gate.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn durable_gate<'a>(
        &self,
        entry: &'a ObjectEntry,
    ) -> Result<MutexGuard<'a, DurableGate>, DataError> {
        self.durable_gate_inner(entry, false, || self.lock_gate(entry))
    }

    fn durable_gate_for_delete<'a>(
        &self,
        entry: &'a ObjectEntry,
    ) -> Result<MutexGuard<'a, DurableGate>, DataError> {
        self.durable_gate_inner(entry, true, || self.lock_gate(entry))
    }

    fn durable_gate_with<'a>(
        &self,
        entry: &'a ObjectEntry,
        lock: impl FnOnce() -> MutexGuard<'a, DurableGate>,
    ) -> Result<MutexGuard<'a, DurableGate>, DataError> {
        self.durable_gate_inner(entry, false, lock)
    }

    fn durable_gate_inner<'a>(
        &self,
        entry: &'a ObjectEntry,
        allow_delete_retry: bool,
        lock: impl FnOnce() -> MutexGuard<'a, DurableGate>,
    ) -> Result<MutexGuard<'a, DurableGate>, DataError> {
        if self.cfg.time_durable_writes {
            self.durable_timing
                .gate_waits
                .fetch_add(1, Ordering::Relaxed);
        }
        let mut gate = lock();
        if self.is_shutdown() {
            return Err(DataError::Draining("service is shutting down".into()));
        }
        match entry.retirement() {
            Some(Retirement::Deleted) => {
                return Err(DataError::NotFound(format!(
                    "object {} was deleted",
                    entry.meta.object_id
                )));
            }
            Some(Retirement::Resynced) => {
                return Err(self.leadership_error("object state was replaced by a resync"));
            }
            Some(Retirement::Unconfirmed) if !(allow_delete_retry && self.log.is_replicated()) => {
                return Err(DataError::NotFound(format!(
                    "creation of object {} was not confirmed",
                    entry.meta.object_id
                )));
            }
            Some(Retirement::DeleteUnconfirmed) if !allow_delete_retry => {
                return Err(DataError::Timeout(format!(
                    "deletion of object {} was not confirmed",
                    entry.meta.object_id
                )));
            }
            Some(Retirement::Unconfirmed | Retirement::DeleteUnconfirmed) | None => {}
        }
        let admitted = ADMITTED_TERM.get();
        if admitted != 0
            && (self.synced_leader_term.load(Ordering::Acquire) != admitted
                || (self.log.has_state_snapshot()
                    && entry.synced_term != 0
                    && entry.synced_term != admitted))
        {
            return Err(
                self.leadership_error("object is no longer synchronized for the admitted term")
            );
        }
        if self.log.is_replicated() {
            if admitted == 0 && self.synced_leader_term.load(Ordering::Acquire) == 0 {
                return Err(self.leadership_error("catalog synchronization is in progress"));
            }
            let applies = &entry.pending_applies;
            if gate.serial_pending || applies.refused.load(Ordering::Acquire) {
                // Slots behind a refused one inherit its generation and are refused in turn.
                // Let them drain so the next submission starts from the current generation.
                applies.wait_empty(self)?;
                applies.refused.store(false, Ordering::Release);
                gate.serial_pending = false;
            }
            (gate.generation, gate.dependency) = applies.submission_generation(self.log.as_ref());
        }
        Ok(gate)
    }

    /// Non-blocking variant of [`Self::durable_gate`] that also requires `entry.pending_applies`
    /// to be empty after a non-blocking drain. Returns `DataError::TxConflict` immediately if
    /// another durable write holds the gate or has pending/parked applies, so cross-region CRDT
    /// sync retries on the next pass without stalling or counting as lost connectivity.
    fn try_durable_gate<'a>(
        &self,
        entry: &'a ObjectEntry,
    ) -> Result<MutexGuard<'a, DurableGate>, DataError> {
        if self.cfg.time_durable_writes {
            self.durable_timing
                .gate_waits
                .fetch_add(1, Ordering::Relaxed);
        }
        let mut gate = match entry.durable_gate.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(DataError::TxConflict(
                    "object is busy; retry cross-region sync".into(),
                ));
            }
        };
        if self.is_shutdown() {
            return Err(DataError::Draining("service is shutting down".into()));
        }
        match entry.retirement() {
            Some(Retirement::Deleted) => {
                return Err(DataError::NotFound(format!(
                    "object {} was deleted",
                    entry.meta.object_id
                )));
            }
            Some(Retirement::Resynced) => {
                return Err(self.leadership_error("object state was replaced by a resync"));
            }
            Some(Retirement::Unconfirmed) => {
                return Err(DataError::NotFound(format!(
                    "creation of object {} was not confirmed",
                    entry.meta.object_id
                )));
            }
            Some(Retirement::DeleteUnconfirmed) => {
                return Err(DataError::Timeout(format!(
                    "deletion of object {} was not confirmed",
                    entry.meta.object_id
                )));
            }
            None => {}
        }
        let admitted = ADMITTED_TERM.get();
        if admitted != 0
            && (self.synced_leader_term.load(Ordering::Acquire) != admitted
                || (self.log.has_state_snapshot()
                    && entry.synced_term != 0
                    && entry.synced_term != admitted))
        {
            return Err(
                self.leadership_error("object is no longer synchronized for the admitted term")
            );
        }
        if self.log.is_replicated() {
            if admitted == 0 && self.synced_leader_term.load(Ordering::Acquire) == 0 {
                return Err(self.leadership_error("catalog synchronization is in progress"));
            }
            let applies = &entry.pending_applies;
            if !applies.try_drain_empty() {
                return Err(DataError::TxConflict(
                    "object has pending durable writes; retry cross-region sync".into(),
                ));
            }
            if gate.serial_pending || applies.refused.load(Ordering::Acquire) {
                applies.refused.store(false, Ordering::Release);
                gate.serial_pending = false;
            }
            (gate.generation, gate.dependency) = applies.submission_generation(self.log.as_ref());
        } else if !entry.pending_applies.try_drain_empty() {
            return Err(DataError::TxConflict(
                "object has pending durable writes; retry cross-region sync".into(),
            ));
        }
        Ok(gate)
    }

    fn timed_commit<T>(
        &self,
        commit: impl FnOnce() -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        let started = self.cfg.time_durable_writes.then(Instant::now);
        let res = commit();
        CONFIRMED.set(true);
        if let Some(started) = started {
            let t = &self.durable_timing;
            t.commits.fetch_add(1, Ordering::Relaxed);
            t.commit_ns
                .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        res
    }

    pub fn durable_timing(&self) -> DurableTiming {
        let t = &self.durable_timing;
        DurableTiming {
            gate_waits: t.gate_waits.load(Ordering::Relaxed),
            gate_wait_ns: t.gate_wait_ns.load(Ordering::Relaxed),
            commits: t.commits.load(Ordering::Relaxed),
            commit_ns: t.commit_ns.load(Ordering::Relaxed),
        }
    }

    fn serving_fences(&self) -> Result<std::sync::RwLockReadGuard<'_, bool>, DataError> {
        let ready = self.fences_ready.read().unwrap_or_else(|e| e.into_inner());
        if !*ready {
            return Err(DataError::Draining(
                "job fences are awaiting log recovery".into(),
            ));
        }
        Ok(ready)
    }

    /// Keep the compare and the WAL handoff on the same side of any raise.
    fn order_job_write<T>(
        &self,
        append: impl FnOnce() -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        if let Some((job, fence, not_after)) = JOB_CALLER.get() {
            let _view = self.serving_fences()?;
            let cell = self.fence_cell(job);
            let _order = cell.order.read().unwrap_or_else(|e| e.into_inner());
            self.check_expiry(job, not_after)?;
            self.compare_grant_fence(job, fence)?;
            return append();
        }
        append()
    }

    fn commit_wal_bytes(&self, wal_payload: &[u8]) -> Result<u64, DataError> {
        let pre_applied = (self.log.is_replicated() && !self.log.has_state_snapshot())
            .then(|| *self.applied_index.lock().unwrap_or_else(|e| e.into_inner()));
        let idx = self.order_job_write(|| {
            CONFIRMED.set(true);
            let res = self.timed_commit(|| match ADMITTED_TERM.get() {
                0 => self.log.append(wal_payload),
                term => self.log.append_for_term(wal_payload, LeaderTerm(term)),
            });
            match &res {
                Ok(_) => PROPOSED.set(true),
                Err(err) if err.outcome_unknown() => {
                    PROPOSED.set(true);
                    self.invalidate_replicated_serving_state(pre_applied);
                }
                Err(_) => {}
            }
            res
        })?;
        if self.log.is_replicated() {
            self.set_applied_index(idx);
        }
        Ok(idx)
    }

    /// Replicate any locally-expired sequences for a WAL-tracked queue in bounded batches so the
    /// replicated state machine and snapshots do not retain expired messages indefinitely.
    fn flush_queue_expired_seqs(&self, entry: &Arc<ObjectEntry>, queue: &QueueObject) {
        if !entry.logged_in_wal_fast.load(Ordering::Acquire) || !queue.has_pending_expired_seqs() {
            return;
        }
        loop {
            let Ok(gate) = self.durable_gate(entry) else {
                break;
            };
            let seqs = queue.try_claim_pending_expired_seqs(MAX_QUEUE_EXPIRE_WAL_BATCH, &[]);
            if seqs.is_empty() {
                break;
            }
            let len = seqs.len();
            let wal = encode_queue_expire_seqs_wal(entry.meta.object_id, &seqs);
            let expire_guard = OwnedExpireFlushGuard::new(Arc::clone(entry), seqs);
            let Ok(enqueued) = self.enqueue_pipelined_under_gate(
                entry,
                gate,
                PipelinedWalPayload {
                    prefix: &[],
                    payload: &wal,
                },
                move || {
                    expire_guard.commit();
                },
            ) else {
                break;
            };
            if self.finish_pipelined_commit(entry, enqueued).is_err() {
                break;
            }
            if len < MAX_QUEUE_EXPIRE_WAL_BATCH {
                break;
            }
        }
    }

    #[inline]
    fn current_entry_term(&self) -> u64 {
        if self.log.is_replicated() {
            self.log.leader_term().0
        } else {
            0
        }
    }

    #[inline]
    /// The term a pipelined write through `entry` is pinned to. Taking leadership on a log with
    /// snapshots replaces every entry, so an entry is good for the term it was built in and a
    /// write through an older one must be refused. A log without snapshots keeps its entries
    /// across terms and uses the request's admission term instead.
    fn expected_entry_term(&self, entry: &ObjectEntry) -> Option<LeaderTerm> {
        (self.log.has_state_snapshot() && entry.synced_term != 0)
            .then_some(LeaderTerm(entry.synced_term))
            .or_else(|| {
                let term = ADMITTED_TERM.get();
                (term != 0).then_some(LeaderTerm(term))
            })
    }

    #[inline]
    fn wait_replicated_read_applies(
        &self,
        entry: &ObjectEntry,
        stale_ok: bool,
    ) -> Result<(), DataError> {
        if self.log.is_replicated() && !stale_ok {
            entry
                .pending_applies
                .wait_in_flight(Some(self.log.as_ref()))?;
        }
        Ok(())
    }

    /// Execute an unconditional durable mutation with strict log-before-mutate AND strict
    /// log-submission apply order, sharing commits across concurrent threads on the same object
    /// in both Raft and local `fdatasync` WAL modes.
    fn commit_ordered_durable<R: Send + 'static>(
        &self,
        entry: &ObjectEntry,
        wal_payload: &[u8],
        apply_fn: impl FnOnce() -> R + Send + 'static,
    ) -> Result<R, DataError> {
        self.commit_ordered_durable_prefixed(entry, &[], wal_payload, apply_fn)
    }

    fn commit_ordered_durable_prefixed<R: Send + 'static>(
        &self,
        entry: &ObjectEntry,
        wal_prefix: &[u8],
        wal_payload: &[u8],
        apply_fn: impl FnOnce() -> R + Send + 'static,
    ) -> Result<R, DataError> {
        let gate = self.durable_gate(entry)?;
        let enqueued = self.enqueue_pipelined_under_gate(
            entry,
            gate,
            PipelinedWalPayload {
                prefix: wal_prefix,
                payload: wal_payload,
            },
            apply_fn,
        )?;
        self.finish_pipelined_commit(entry, enqueued)
    }

    fn enqueue_pipelined_under_gate<'a, R: Send + 'static>(
        &'a self,
        entry: &'a ObjectEntry,
        gate: MutexGuard<'_, DurableGate>,
        wal: PipelinedWalPayload<'_>,
        apply_fn: impl FnOnce() -> R + Send + 'static,
    ) -> Result<PipelinedEnqueue<'a, R>, DataError> {
        self.enqueue_write(entry, &gate, wal, apply_fn)
    }

    /// A state-dependent writer retains the gate through its decision, receipt and apply.
    fn commit_serial<R: Send + 'static>(
        &self,
        entry: &Arc<ObjectEntry>,
        gate: &mut DurableGate,
        payload: &[u8],
        apply: impl FnOnce(&PrimitiveBody) -> R + Send + 'static,
    ) -> Result<R, DataError> {
        if !self.log.is_replicated() {
            self.commit_wal_bytes(payload)?;
            return Ok(entry.pending_applies.apply(|| apply(&entry.body)));
        }
        let target = Arc::clone(entry);
        let pending = self.enqueue_write(
            entry,
            gate,
            PipelinedWalPayload {
                prefix: &[],
                payload,
            },
            move || apply(&target.body),
        )?;
        // An unconditional pipelined add must recheck its bounds after a parked set.
        gate.serial_pending = true;
        let result = self.finish_pipelined_commit(entry, pending);
        gate.serial_pending = entry.pending_applies.pending_count() != 0;
        result
    }

    fn enqueue_write<'a, R: Send + 'static>(
        &'a self,
        entry: &'a ObjectEntry,
        gate: &DurableGate,
        wal: PipelinedWalPayload<'_>,
        apply_fn: impl FnOnce() -> R + Send + 'static,
    ) -> Result<PipelinedEnqueue<'a, R>, DataError> {
        self.ensure_object_logged(entry)?;

        if self.log.is_replicated() {
            // Insert the apply slot BEFORE submitting to Raft so no linearizable ReadIndex can
            // finish after commit without seeing this write in `pending_applies`.
            let result_cell = Arc::new((AtomicBool::new(false), Mutex::new(None)));
            let cell_writer = Arc::clone(&result_cell);
            let order_key = entry.pending_applies.enqueue(
                0,
                gate.generation,
                Box::new(move || {
                    let res = apply_fn();
                    *cell_writer.1.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                    cell_writer.0.store(true, Ordering::Release);
                }),
            )?;
            let mut reservation = ApplyReservation {
                service: self,
                queue: Cow::Borrowed(&entry.pending_applies),
                order_key,
                submitted: None,
                armed: true,
            };
            let expected_term = self.expected_entry_term(entry);
            let pre_applied = (!self.log.has_state_snapshot())
                .then(|| *self.applied_index.lock().unwrap_or_else(|e| e.into_inner()));
            let submit_res = self.order_job_write(|| {
                if wal.prefix.is_empty() {
                    self.log
                        .append_enqueue_for_term(wal.payload, expected_term, gate.dependency)
                } else {
                    self.log.append_enqueue_prefixed_for_term(
                        wal.prefix,
                        wal.payload,
                        expected_term,
                        gate.dependency,
                    )
                }
            });
            // The log's own answer: a refusal is definite and a timeout is not, with or
            // without a barrier.
            let (index, sync_tok) = submit_res.inspect_err(|err| {
                CONFIRMED.set(true);
                if err.outcome_unknown() {
                    PROPOSED.set(true);
                    self.invalidate_replicated_serving_state(pre_applied);
                }
            })?;
            PROPOSED.set(true);
            // A log that committed inside the enqueue reports the index here and none from
            // the wait.
            if sync_tok == 0 && index > 0 {
                self.set_applied_index(index);
            }
            reservation.submitted = Some(sync_tok);
            // No later submission can take the gate yet. Final shutdown may have removed
            // this slot while the adapter was submitting it.
            let mut queue = entry
                .pending_applies
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = queue.slots.back_mut() {
                slot.sync_tok = sync_tok;
            } else {
                reservation.armed = false;
                CONFIRMED.set(true);
                self.log.forget_unresolved(sync_tok);
                return Err(DataError::Timeout(
                    "service stopped during submission".into(),
                ));
            }
            drop(queue);
            return Ok(PipelinedEnqueue::Pending {
                reservation,
                sync_tok,
                result_cell,
            });
        }

        // Local WAL path:
        // - If `sync_tok == 0` (`WalBuffered`, `InMemory`, or already-synced log), apply directly
        //   under `gate` with zero heap allocation and zero `pending_applies` traffic.
        // - If `sync_tok > 0` (`WalFdatasyncGroupCommit`), enqueue into `pending_applies` and
        //   release `gate` before waiting on `fdatasync`.
        let (_, sync_tok) = self.order_job_write(|| {
            if wal.prefix.is_empty() {
                self.log.append_enqueue(wal.payload)
            } else {
                self.log.append_enqueue_prefixed(wal.prefix, wal.payload)
            }
        })?;
        if sync_tok == 0 && entry.pending_applies.pending_count() == 0 {
            return Ok(PipelinedEnqueue::Immediate(
                entry.pending_applies.apply(apply_fn),
            ));
        }
        let result_cell = Arc::new((AtomicBool::new(false), Mutex::new(None)));
        let cell_writer = Arc::clone(&result_cell);
        let order_key = entry.pending_applies.enqueue(
            sync_tok,
            0,
            Box::new(move || {
                let res = apply_fn();
                *cell_writer.1.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                cell_writer.0.store(true, Ordering::Release);
            }),
        )?;
        Ok(PipelinedEnqueue::Pending {
            reservation: ApplyReservation {
                service: self,
                queue: Cow::Borrowed(&entry.pending_applies),
                order_key,
                submitted: Some(sync_tok),
                armed: true,
            },
            sync_tok,
            result_cell,
        })
    }

    /// Wait for the enqueued commit outside `durable_gate`, then drain `pending_applies` in
    /// exact submission order and return the apply result.
    fn finish_pipelined_commit<R>(
        &self,
        entry: &ObjectEntry,
        enqueued: PipelinedEnqueue<'_, R>,
    ) -> Result<R, DataError> {
        let (mut reservation, sync_tok, result_cell) = match enqueued {
            PipelinedEnqueue::Immediate(res) => return Ok(res),
            PipelinedEnqueue::Pending {
                reservation,
                sync_tok,
                result_cell,
            } => (reservation, sync_tok, result_cell),
        };

        let order_key = reservation.order_key;
        CONFIRMED.set(true);
        let receipt = self.timed_commit(|| self.log.wait_synced_index(sync_tok));
        reservation.armed = false;
        match receipt {
            Ok(raft_idx) => {
                if self.log.is_replicated() && raft_idx > 0 {
                    self.set_applied_index(raft_idx);
                }
                #[cfg(test)]
                if let Some(capture) = parked_export::BEFORE_ADD.take() {
                    capture();
                }
                if !result_cell.0.load(Ordering::Acquire) {
                    let drained = if let Some(synced_tok) = self.log.synced_token() {
                        entry
                            .pending_applies
                            .drain_synced(order_key, synced_tok.max(sync_tok))
                    } else {
                        false
                    };
                    if !drained && !result_cell.0.load(Ordering::Acquire) {
                        entry.pending_applies.finish_and_drain(order_key, true);
                    }
                }
                let out = result_cell
                    .1
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    .ok_or_else(|| {
                        DataError::Timeout("service stopped before applying receipt".into())
                    })?;
                Ok(out)
            }
            Err(err) => {
                if matches!(err, DataError::NotLeader { .. }) {
                    // Set before the slot leaves the queue: an empty queue has no flag to come.
                    entry.pending_applies.refused.store(true, Ordering::Release);
                }
                if self.log.is_unresolved(sync_tok) {
                    reservation.park(sync_tok);
                } else {
                    entry
                        .pending_applies
                        .mark_and_drain_nonblocking(order_key, false);
                }
                Err(err)
            }
        }
    }

    /// Serialize per-object `WAL_CMD_CREATE_OBJECT` persistence via `entry.wal_create_mu` so no
    /// concurrent thread can ever observe `logged == true` before `WAL_CMD_CREATE_OBJECT` has
    /// actually been committed to WAL + quorum.
    fn ensure_object_logged(&self, entry: &ObjectEntry) -> Result<(), DataError> {
        if entry.logged_in_wal_fast.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut logged = entry
            .wal_create_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *logged {
            return Ok(());
        }
        match entry.retirement() {
            Some(Retirement::Deleted | Retirement::Unconfirmed) => {
                return Err(DataError::NotFound(format!(
                    "object {} was deleted",
                    entry.meta.object_id
                )));
            }
            Some(Retirement::Resynced) => {
                return Err(self.leadership_error("object state was replaced by a resync"));
            }
            Some(Retirement::DeleteUnconfirmed) => {
                return Err(DataError::Timeout(format!(
                    "deletion of object {} was not confirmed",
                    entry.meta.object_id
                )));
            }
            None => {}
        }
        let (read_token, write_token) = match &entry.body {
            PrimitiveBody::Future(f) => f.tokens(),
            _ => (0, 0),
        };
        let mut w = BinWriter::with_capacity(128);
        encode_wal_create_object(
            &mut w,
            entry.meta.object_id,
            &entry.create_params,
            read_token,
            write_token,
            entry.meta.standalone_expires_at_ms,
        );
        self.commit_wal_bytes(w.as_slice()).inspect_err(|err| {
            if matches!(err, DataError::Timeout(_)) {
                entry.create_append_timed_out.store(true, Ordering::Release);
            }
        })?;
        #[cfg(test)]
        if let Some(hook) = abandoned::AFTER_CREATE_COMMIT.take() {
            hook();
        }
        *logged = true;
        entry.logged_in_wal_fast.store(true, Ordering::Release);
        #[cfg(test)]
        if let Some(hook) = abandoned::AFTER_CREATE_MARKED.take() {
            hook();
        }
        Ok(())
    }

    fn lookup_object_unchecked(&self, object_id: u64) -> Result<Arc<ObjectEntry>, DataError> {
        let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
        cat.by_id
            .get(&object_id)
            .cloned()
            .ok_or_else(|| DataError::NotFound(format!("object {object_id} not found")))
    }

    fn lookup_object(
        &self,
        caller: Caller<'_>,
        object_id: u64,
        opcode: Opcode,
    ) -> Result<Arc<ObjectEntry>, DataError> {
        if let Caller::Job(grant) = caller {
            self.check_expiry(grant.grant().job_id, grant.grant().not_after_unix_ms)?;
        }
        let entry = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = cat.by_id.get(&object_id) else {
                return Err(DataError::NotFound(format!("object {object_id} not found")));
            };
            Arc::clone(entry)
        };
        let waited_pending = if self.creation_pending(&entry) {
            self.resolve_pending_lookup(&entry, object_id, opcode)?;
            true
        } else {
            false
        };
        if let Err(unauth) = authorize_reserved(caller, entry.meta.reserved_namespace, opcode) {
            if can_read_reserved(caller) {
                return Err(unauth);
            }
            return Err(DataError::NotFound(format!("object {object_id} not found")));
        }
        if let Caller::Job(grant) = caller {
            grant.check_object_permission(
                opcode,
                entry.meta.object_id,
                entry.meta.kind,
                &entry.meta.namespace,
            )?;
            let raised_at = grant.raised_at();
            if entry.settled_through.load(Ordering::Acquire) < raised_at {
                self.settle_before(&entry, raised_at)?;
                // The grant may have expired or been superseded while waiting for prior
                // writers to settle; re-check before handing the entry to the caller.
                self.recheck_grant(caller)?;
            } else if waited_pending {
                // The grant may have expired or been superseded while waiting in `settle_pending`.
                self.recheck_grant(caller)?;
            }
        }
        Ok(entry)
    }

    #[cold]
    fn resolve_pending_lookup(
        &self,
        entry: &Arc<ObjectEntry>,
        object_id: u64,
        opcode: Opcode,
    ) -> Result<(), DataError> {
        self.settle_pending(std::slice::from_ref(entry))?;
        if !self.creation_pending(entry) {
            return Ok(());
        }
        if opcode == Opcode::DeleteObject
            && self.log.is_replicated()
            && entry.create_append_timed_out.load(Ordering::Acquire)
        {
            return Ok(());
        }
        Err(DataError::NotFound(format!("object {object_id} not found")))
    }

    /// A placement that took a job over sees what was ordered on the object before its fence
    /// rose: a record the log took earlier may still be waiting to be applied, or an earlier
    /// delete / session close may still be unlinking the object or releasing its locks.
    #[cold]
    fn settle_before(&self, entry: &Arc<ObjectEntry>, raised_at: u64) -> Result<(), DataError> {
        drop(self.durable_gate(entry)?);
        entry
            .pending_applies
            .wait_in_flight(self.log.is_replicated().then_some(self.log.as_ref()))?;
        if self.pending_session_closes.load(Ordering::Acquire) != 0 {
            drop(
                self.session_close_gate
                    .write()
                    .unwrap_or_else(|e| e.into_inner()),
            );
        }
        {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            if !cat
                .by_id
                .get(&entry.meta.object_id)
                .is_some_and(|cur| Arc::ptr_eq(cur, entry))
            {
                return Err(DataError::NotFound(format!(
                    "object {} not found",
                    entry.meta.object_id
                )));
            }
        }
        entry
            .settled_through
            .fetch_max(raised_at, Ordering::Release);
        Ok(())
    }

    /// Whether the catalog still holds, under its number, the entry a by-name request resolved.
    /// A recovery can have dropped it and given the number to another object, which the
    /// request must neither log nor change.
    fn confirm_opened(
        &self,
        caller: Caller<'_>,
        opened: &Arc<ObjectEntry>,
        opcode: Opcode,
    ) -> Result<(), DataError> {
        let current = self.lookup_object(caller, opened.meta.object_id, opcode)?;
        if !Arc::ptr_eq(&current, opened) {
            return Err(self.leadership_error("the object was replaced while it was opened"));
        }
        Ok(())
    }

    /// Start checking job grants: `verifier` holds the signing keys, and a grant must name
    /// `audience`. Returns `false` if the node already has them.
    pub fn require_grants(&self, verifier: DataGrantVerifier, audience: impl Into<String>) -> bool {
        self.grant_check
            .set(GrantCheck {
                verifier,
                audience: audience.into(),
            })
            .is_ok()
    }

    /// Whether a `worker` peer needs a grant on this node.
    pub fn grants_required(&self) -> bool {
        self.grant_check.get().is_some()
    }

    /// Verify the signed grant a connection presented with `GrantPresent`. `presenter` is the
    /// SPIFFE URI of the connection's verified peer.
    pub fn verify_grant(&self, bytes: &[u8], presenter: &str) -> Result<JobGrant, DataError> {
        self.admit_grant(self.decode_grant(bytes, presenter)?)
    }

    pub(crate) fn decode_grant(
        &self,
        bytes: &[u8],
        presenter: &str,
    ) -> Result<DataGrant, DataError> {
        let Some(check) = self.grant_check.get() else {
            return Err(DataError::InvalidArgument(
                "this node was not given grant keys".into(),
            ));
        };
        let grant = check
            .verifier
            .verify(bytes, self.clock.now_ms())
            .map_err(|err| match err {
                DataGrantError::TooLarge | DataGrantError::Malformed(_) => {
                    DataError::InvalidArgument(err.to_string())
                }
                DataGrantError::Expired => {
                    self.grant_refused_expired.fetch_add(1, Ordering::Relaxed);
                    DataError::Unauthorized(err.to_string())
                }
                _ => DataError::Unauthorized(err.to_string()),
            })?;
        if grant.audience != check.audience {
            return Err(DataError::Unauthorized(format!(
                "the grant is for audience '{}', not this node",
                grant.audience
            )));
        }
        if is_reserved_namespace(&grant.namespace) {
            return Err(DataError::Unauthorized(
                "a grant cannot name a reserved namespace".into(),
            ));
        }
        if grant.holder != presenter {
            return Err(DataError::Unauthorized(format!(
                "the grant was issued to '{}', not to '{presenter}'",
                grant.holder
            )));
        }
        Ok(grant)
    }

    /// Holds the grant to its job's fence: below it the grant is refused, above it the fence is
    /// raised (and committed) before the grant is accepted.
    pub(crate) fn admit_grant(&self, grant: DataGrant) -> Result<JobGrant, DataError> {
        let job_id = grant.job_id;
        let fence = JobFence {
            incarnation: grant.incarnation,
            epoch: grant.epoch.0,
        };
        let mut admitted_term = 0u64;
        if self.log.is_replicated() {
            self.log.check_leader()?;
            admitted_term = self.ensure_leader_synced()?;
            self.log.linearize_barrier()?;
            // A barrier in a later term cannot certify the serving state synced in an earlier one.
            if self.synced_leader_term.load(Ordering::Acquire) != self.log.leader_term().0
                || self.log.leader_term().0 != admitted_term
            {
                return Err(DataError::Timeout(
                    "leader term changed during grant admission".into(),
                ));
            }
        }
        let _gate = self
            .session_lifecycle_gate
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let _view = self.serving_fences()?;
        let cell = self.fence_cell(job_id);
        let order = cell.order.write().unwrap_or_else(|e| e.into_inner());
        let (highest, committed, mut raised_at, superseded_oids) = {
            let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            (
                sessions.highest_fence(job_id),
                sessions.committed_fence(job_id),
                sessions.fence_raised_at(job_id),
                sessions.superseded_ephemeral_objects(job_id, fence),
            )
        };
        let entries = self.catalog_entries(&superseded_oids);
        match highest {
            Some(highest) if fence < highest => {
                self.grant_refused_fenced.fetch_add(1, Ordering::Relaxed);
                return Err(DataError::FencingTokenStale(format!(
                    "{job_id} {fence} < active {highest}"
                )));
            }
            Some(_) if committed == Some(fence) => {}
            _ => {
                let now_ms = self.clock.now_ms();
                let mut w = BinWriter::with_capacity(40);
                w.write_u8(WAL_CMD_FENCE_RAISE);
                w.write_u16(job_id.shard);
                w.write_u64(job_id.sequence);
                w.write_u64(fence.incarnation);
                w.write_u64(fence.epoch);
                w.write_u64(now_ms);
                let _term = (admitted_term != 0).then(|| AdmittedTerm::enter(admitted_term));
                let index = match self.commit_wal_bytes(w.as_slice()) {
                    Ok(index) => index,
                    Err(err) => {
                        if err.outcome_unknown() {
                            for entry in &entries {
                                entry.retire_if_live(Retirement::DeleteUnconfirmed);
                            }
                        }
                        if matches!(err, DataError::Timeout(_)) {
                            self.mark_fence_unconfirmed(&cell, job_id, fence);
                        }
                        return Err(err);
                    }
                };
                self.apply_fence_raise(&cell, job_id, fence, index, now_ms);
                raised_at = index;
            }
        }
        #[cfg(test)]
        tests::before_grant_counter_sample();
        let moves = cell.moves();
        drop(order);
        Ok(JobGrant::fenced(grant, cell, moves, raised_at))
    }

    fn fence_cell(&self, job_id: JobId) -> Arc<FenceCell> {
        let mut cells = self.grant_fences.lock().unwrap_or_else(|e| e.into_inner());
        if !cells.contains_key(&job_id) && cells.len() >= 1024 && cells.len().is_power_of_two() {
            // A handle or lock holder owns another Arc, so it keeps the same ordering lock.
            cells.retain(|_, cell| Arc::strong_count(cell) > 1);
        }
        Arc::clone(cells.entry(job_id).or_default())
    }

    fn check_expiry(&self, job: JobId, not_after: u64) -> Result<(), DataError> {
        crate::auth::check_grant_expiry(job, not_after, self.clock.now_ms()).inspect_err(|_| {
            self.grant_refused_expired.fetch_add(1, Ordering::Relaxed);
        })
    }

    fn mutation_check<'a>(&'a self, caller: Caller<'a>) -> MutationCheck<'a> {
        MutationCheck(match caller {
            Caller::Job(grant) => Some((self, grant)),
            _ => None,
        })
    }

    /// Holds a request that waited to its grant again before it is served: the grant may have
    /// expired, or its placement been superseded, while it waited.
    fn recheck_grant(&self, caller: Caller<'_>) -> Result<(), DataError> {
        let Caller::Job(grant) = caller else {
            return Ok(());
        };
        self.check_expiry(grant.grant().job_id, grant.grant().not_after_unix_ms)?;
        self.check_grant_fence(grant)
    }

    fn check_grant_fence(&self, grant: &JobGrant) -> Result<(), DataError> {
        let Some(moves) = grant.fence_moves() else {
            return Ok(());
        };
        let _view = self.serving_fences()?;
        self.compare_grant_fence(grant.grant().job_id, grant.fence())?;
        grant.fence_holds_at(moves);
        Ok(())
    }

    fn compare_grant_fence(&self, job_id: JobId, fence: JobFence) -> Result<(), DataError> {
        let highest = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .highest_fence(job_id);
        if let Some(highest) = highest
            && fence < highest
        {
            self.grant_refused_fenced.fetch_add(1, Ordering::Relaxed);
            return Err(DataError::FencingTokenStale(format!(
                "{job_id} {fence} < active {highest}"
            )));
        }
        Ok(())
    }

    fn lookup_object_kind(
        &self,
        caller: Caller<'_>,
        object_id: u64,
        expected: ObjectKind,
        opcode: Opcode,
    ) -> Result<Arc<ObjectEntry>, DataError> {
        let entry = self.lookup_object(caller, object_id, opcode)?;
        if entry.meta.kind != expected {
            return Err(DataError::KindMismatch(format!(
                "object {object_id} is {:?}, expected {expected:?}",
                entry.meta.kind
            )));
        }
        Ok(entry)
    }

    fn lookup_lock_object(
        &self,
        caller: Caller<'_>,
        object_id: u64,
        opcode: Opcode,
    ) -> Result<Arc<ObjectEntry>, DataError> {
        let entry = self.lookup_object(caller, object_id, opcode)?;
        if !entry.meta.kind.is_lock() {
            return Err(DataError::KindMismatch(format!(
                "object {object_id} is {:?}, expected Lock/RLock/RWLock",
                entry.meta.kind
            )));
        }
        Ok(entry)
    }

    /// Register a cancellable stream guard scoped to `(conn_id, stream_id)`.
    fn register_stream_cancel(
        &self,
        conn_id: u64,
        stream_id: u64,
    ) -> Option<StreamCancelGuard<'_>> {
        if stream_id == 0 {
            return None;
        }
        let flag = Arc::new(AtomicBool::new(false));
        {
            let mut map = self
                .inflight_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.insert((conn_id, stream_id), Arc::clone(&flag));
        }
        Some(StreamCancelGuard {
            svc: self,
            conn_id,
            stream_id,
            flag,
        })
    }

    /// Cancel an in-flight `(conn_id, target_stream_id)`, waking blocked waiters promptly.
    pub fn cancel_stream_for_conn(&self, conn_id: u64, target_stream_id: u64) -> bool {
        let found = {
            let map = self
                .inflight_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(flag) = map.get(&(conn_id, target_stream_id)) {
                flag.store(true, Ordering::SeqCst);
                true
            } else {
                false
            }
        };
        let mut cancelled_async = 0usize;
        if found {
            let entries: Vec<Arc<ObjectEntry>> = {
                let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
                cat.by_id.values().cloned().collect()
            };
            for e in entries {
                e.wake_waiters();
                if let PrimitiveBody::Ring(r) = &e.body {
                    cancelled_async +=
                        r.cancel_async_waiters_for_conn(conn_id, Some(target_stream_id));
                }
            }
        } else {
            let entries: Vec<Arc<ObjectEntry>> = {
                let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
                cat.by_id.values().cloned().collect()
            };
            for e in entries {
                if let PrimitiveBody::Ring(r) = &e.body {
                    cancelled_async +=
                        r.cancel_async_waiters_for_conn(conn_id, Some(target_stream_id));
                }
            }
        }
        found || cancelled_async > 0
    }

    /// Cancel all direct-parked async ring waiters belonging to `conn_id` (e.g. on disconnect).
    pub(crate) fn cancel_async_waiters_for_conn(&self, conn_id: u64) {
        let entries: Vec<Arc<ObjectEntry>> = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.by_id.values().cloned().collect()
        };
        for e in entries {
            if let PrimitiveBody::Ring(r) = &e.body {
                r.cancel_async_waiters_for_conn(conn_id, None);
            }
        }
    }

    /// Non-blocking `RingFetch` fast path for `RvrpServer`:
    /// - Returns `Ok(Ok(TryRingFetch::Ready))` if encoded directly into `out`.
    /// - Returns `Ok(Ok(TryRingFetch::Parked))` if registered directly on the `RingObject`.
    /// - Returns `Ok(Ok(TryRingFetch::FallbackToWorker))` if this request requires remote
    ///   forwarding or replicated `ReadIndex` (so the caller should park on `ConnWorker`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_ring_fetch_or_park<F, E>(
        &self,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
        make_waiter: F,
    ) -> Result<Result<TryRingFetch, DataError>, E>
    where
        F: FnOnce(
            String,
            u64,
            u64,
            usize,
            usize,
            Instant,
            BlobSpiller,
        ) -> Result<AsyncRingWaiter, E>,
    {
        if !self.serving_ready.load(Ordering::Acquire) {
            return Ok(Err(self.not_serving_error()));
        }
        // Opening the serving service has already initialized the node's shared stop handle.
        // A stopped fetch goes through dispatch so a handoff can run on the connection worker.
        if self.log.is_replicated()
            && ((flags & FLAG_STALE_OK) == 0 || self.log.check_state().is_err())
        {
            return Ok(Ok(TryRingFetch::FallbackToWorker));
        }
        let mut r = BinReader::new(payload);
        let (object_id, reader_id, from_seq, max_items, max_bytes, wait_ms) = match (|| {
            let object_id = r.read_u64()?;
            let reader_id = r.read_str_slice()?;
            let from_seq = r.read_u64()?;
            let max_items = r.read_u32()?;
            let max_bytes = r.read_u32()?;
            let wait_ms = r.read_u32()?;
            r.finish()?;
            Ok::<_, DataError>((
                object_id, reader_id, from_seq, max_items, max_bytes, wait_ms,
            ))
        })() {
            Ok(v) => v,
            Err(e) => return Ok(Err(e)),
        };

        let entry =
            match self.lookup_object_kind(caller, object_id, ObjectKind::Ring, Opcode::RingFetch) {
                Ok(e) => e,
                Err(e) => return Ok(Err(e)),
            };
        if !reader_id.is_empty()
            && let Err(e) =
                authorize_reserved_write(caller, entry.meta.reserved_namespace, Opcode::RingFetch)
        {
            return Ok(Err(e));
        }
        if entry.is_remote_global(&self.cfg.region_name) {
            return Ok(Ok(TryRingFetch::FallbackToWorker));
        }

        let PrimitiveBody::Ring(ref ring) = entry.body else {
            unreachable!();
        };
        out.clear();
        let spiller = self.spiller.clone();
        match ring.try_fetch_or_register_waiter(
            reader_id,
            from_seq,
            max_items,
            max_bytes,
            wait_ms,
            &self.spiller,
            &self.shutdown,
            out,
            |start_seq, item_limit, byte_budget, deadline| {
                make_waiter(
                    reader_id.to_owned(),
                    from_seq,
                    start_seq,
                    item_limit,
                    byte_budget,
                    deadline,
                    spiller,
                )
            },
        ) {
            Ok(Ok(true)) => {
                if self.log.is_replicated()
                    && let Err(stop) = self.log.check_state()
                {
                    out.clear();
                    return Ok(Err(stop));
                }
                Ok(Ok(TryRingFetch::Ready))
            }
            Ok(Ok(false)) => {
                self.reaper.register_local(&entry);
                Ok(Ok(TryRingFetch::Parked))
            }
            Ok(Err(e)) => Ok(Err(e)),
            Err(e) => Err(e),
        }
    }

    /// Cancellable streams currently registered under `stream_id`, across all connections.
    pub fn inflight_streams_with_id(&self, stream_id: u64) -> usize {
        self.inflight_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .filter(|&&(_, sid)| sid == stream_id)
            .count()
    }

    #[cfg(test)]
    pub(crate) fn queue_counts_for_test(&self, object_id: u64) -> (u64, u64) {
        let entry = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.by_id.get(&object_id).cloned().expect("queue exists")
        };
        let PrimitiveBody::Queue(ref q) = entry.body else {
            panic!("object {object_id} is not a queue");
        };
        let st = q.stats(self.clock.now_ms());
        (st.queued, st.in_flight)
    }

    /// Cancel an in-flight stream on default connection `0` (for direct `dispatch_frame` callers).
    pub fn cancel_stream(&self, target_stream_id: u64) -> bool {
        self.cancel_stream_for_conn(0, target_stream_id)
    }

    /// Primary wire request dispatcher (default `conn_id = 0` for direct in-process callers).
    /// Refuses requests on a local log until [`DataService::start_serving`] succeeds.
    pub fn dispatch_frame(
        &self,
        opcode: Opcode,
        flags: u16,
        stream_id: u64,
        req_payload: Vec<u8>,
        out: &mut BinWriter,
    ) -> (Result<(), DataError>, Vec<u8>) {
        self.dispatch_frame_for_conn(0, opcode, flags, stream_id, req_payload, out)
    }

    /// Connection-scoped wire request dispatcher isolating `inflight_streams` by `(conn_id, stream_id)`.
    /// Refuses requests on a local log until [`DataService::start_serving`] succeeds.
    pub fn dispatch_frame_for_conn(
        &self,
        conn_id: u64,
        opcode: Opcode,
        flags: u16,
        stream_id: u64,
        req_payload: Vec<u8>,
        out: &mut BinWriter,
    ) -> (Result<(), DataError>, Vec<u8>) {
        self.dispatch_frame_for_caller(
            conn_id,
            Caller::None,
            opcode,
            flags,
            stream_id,
            req_payload,
            out,
        )
    }

    /// Connection-scoped wire request dispatcher carrying the connection's verified [`Caller`].
    /// Refuses requests on a local log until [`DataService::start_serving`] succeeds.
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_frame_for_caller(
        &self,
        conn_id: u64,
        caller: Caller<'_>,
        opcode: Opcode,
        flags: u16,
        stream_id: u64,
        req_payload: Vec<u8>,
        out: &mut BinWriter,
    ) -> (Result<(), DataError>, Vec<u8>) {
        if !self.serving_ready.load(Ordering::Acquire) {
            out.clear();
            return (Err(self.not_serving_error()), req_payload);
        }
        let _caller = JobCallerGuard::enter(caller);
        #[cfg(test)]
        if opcode == Opcode::CounterAdd
            && let Some(streams) = self.dispatched_add_streams.get()
        {
            streams.lock().unwrap().push(stream_id);
        }
        let _frame = DispatchFrame::enter();
        if !self.log.is_replicated() {
            return self.dispatch_frame_inner(
                conn_id,
                caller,
                opcode,
                flags,
                stream_id,
                req_payload,
                out,
            );
        }
        if !is_replicated_mutating_opcode(opcode) {
            let (res, payload) = self.dispatch_frame_inner(
                conn_id,
                caller,
                opcode,
                flags,
                stream_id,
                req_payload,
                out,
            );
            // A barrier that succeeded in a later term says nothing for a catalog synchronized
            // in an earlier one, whether the read found a value there or found nothing.
            let term = ADMITTED_TERM.replace(0);
            if !FORWARDED.get() && !self.term_stands(term, &res) {
                out.clear();
                // A refusal says nothing happened, and the cursor has moved.
                let err = if UNLOGGED_EFFECT.get() {
                    DataError::Timeout(
                        "read admission term no longer stands after a cursor operation".into(),
                    )
                } else {
                    self.leadership_error("read admission term no longer stands")
                };
                return (Err(err), payload);
            }
            // Only requests that assert synchronized data state are refused on a stopped member;
            // member-local/control requests (BlobRoots, Ping, Hello, CancelStream, GrantPresent)
            // answer as before.
            if is_replicated_read_opcode(opcode)
                && let Err(stop) = self.log.check_state()
            {
                out.clear();
                let err = match res {
                    Err(err) if err.outcome_unknown() => err,
                    _ if UNLOGGED_EFFECT.get() => {
                        DataError::Timeout(format!("request may have taken effect: {stop}"))
                    }
                    _ => stop,
                };
                return (Err(err), payload);
            }
            return (res, payload);
        }

        let (mut res, payload) =
            self.dispatch_frame_inner(conn_id, caller, opcode, flags, stream_id, req_payload, out);
        let term = ADMITTED_TERM.replace(0);
        // A forwarded answer came from the object's home region and does not rest on this
        // member's catalog, so do not run a local leadership barrier for it.
        if !CONFIRMED.get()
            && !FORWARDED.get()
            && !matches!(
                res,
                Err(DataError::NotLeader { .. } | DataError::Draining(_))
            )
            && !res.as_ref().is_err_and(DataError::outcome_unknown)
            && let Err(err) = self.confirm_local_answer(
                if res.is_err() || OBSERVED.get() {
                    term
                } else {
                    0
                },
                &res,
                PROPOSED.get() || UNLOGGED_EFFECT.get(),
            )
        {
            out.clear();
            res = Err(err);
        }
        if !COMPLETION_CHECKED.get()
            && let Err(stop) = self.log.check_state()
        {
            out.clear();
            let may_have_effect = PROPOSED.get() || UNLOGGED_EFFECT.get();
            let err = match res {
                Err(err) if err.outcome_unknown() => err,
                _ if may_have_effect => {
                    DataError::Timeout(format!("request may have committed: {stop}"))
                }
                _ => stop,
            };
            return (Err(err), payload);
        }
        (res, payload)
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_frame_inner(
        &self,
        conn_id: u64,
        caller: Caller<'_>,
        opcode: Opcode,
        flags: u16,
        stream_id: u64,
        req_payload: Vec<u8>,
        out: &mut BinWriter,
    ) -> (Result<(), DataError>, Vec<u8>) {
        out.clear();
        if self.shutdown.load(Ordering::Relaxed) && opcode != Opcode::Ping {
            return (
                Err(DataError::Draining("server is shutting down".into())),
                req_payload,
            );
        }
        if let Caller::Job(grant) = caller {
            let refused = match grant_rule(opcode) {
                GrantRule::Never => Err(DataError::Unauthorized(format!(
                    "{opcode:?} is not available under a job's grant"
                ))),
                _ => self.check_expiry(grant.grant().job_id, grant.grant().not_after_unix_ms),
            };
            if let Err(err) = refused {
                return (Err(err), req_payload);
            }
        }

        // In Raft mode every mutation is proposed; a leader-local write would be lost on failover.
        let durable_flag = (flags & FLAG_DURABLE) != 0 || self.log.is_replicated();
        let stale_ok = (flags & FLAG_STALE_OK) != 0 && opcode != Opcode::CancelStream;
        let mut follower_read = false;
        if matches!(
            opcode,
            Opcode::ListObjects
                | Opcode::ObjectScan
                | Opcode::OpenObject
                | Opcode::CreateOrOpenObject
        ) {
            READ_STARTED.set(Some(Instant::now()));
        }

        if self.log.is_replicated() {
            if is_replicated_mutating_opcode(opcode) {
                match self
                    .log
                    .check_leader()
                    .and_then(|()| self.ensure_leader_synced())
                {
                    Ok(term) => ADMITTED_TERM.set(term),
                    Err(err) => return (Err(err), req_payload),
                }
            } else if is_replicated_read_opcode(opcode)
                || (opcode == Opcode::CancelStream && matches!(caller, Caller::Job(_)))
            {
                if self.log.is_leader() {
                    // ReadIndex: a deposed leader still believes it leads until check_quorum fires.
                    let synced = self.ensure_leader_synced().and_then(|term| {
                        if stale_ok {
                            Ok(())
                        } else {
                            ADMITTED_TERM.set(term);
                            self.log.linearize_barrier().map(drop)
                        }
                    });
                    if let Err(err) = synced {
                        return (Err(err), req_payload);
                    }
                } else if stale_ok {
                    if let Err(err) = self.sync_from_log_as_follower() {
                        return (Err(err), req_payload);
                    }
                    follower_read = true;
                } else {
                    // Refused even if an election has made this member the leader since it
                    // looked: nothing above synchronized it for that term.
                    let err = self.leadership_error("this member did not lead when the read came");
                    return (Err(err), req_payload);
                }
            }
        }
        // After the resync above, so a member that has just taken over compares with the fence
        // the group committed and not with the one it last applied.
        if let Caller::Job(grant) = caller
            && !matches!(opcode, Opcode::Hello | Opcode::Ping)
            && let Err(err) = self.check_grant_fence(grant)
        {
            return (Err(err), req_payload);
        }

        // Zero-copy fast path for RingAppend and QueuePut (transfers `req_payload` into Arc
        // only when no oversized spilled sibling would pin the request buffer).
        match opcode {
            Opcode::RingAppend => {
                return self.handle_ring_append_owned(
                    caller,
                    flags,
                    durable_flag,
                    req_payload,
                    out,
                );
            }
            Opcode::QueuePut => {
                return self.handle_queue_put_owned(caller, flags, durable_flag, req_payload, out);
            }
            _ => {}
        }

        let res = match opcode {
            Opcode::Hello => self.handle_hello(&req_payload, out),
            Opcode::Ping => self.handle_ping(&req_payload, out),
            Opcode::OpenSession => self.handle_open_session(&req_payload, out),
            Opcode::SessionOpenFenced => self.handle_session_open_fenced(&req_payload, out),
            Opcode::HeartbeatSession => self.handle_heartbeat_session(&req_payload, out),
            Opcode::CloseSession => self.handle_close_session(&req_payload, out),
            Opcode::CreateOrOpenObject => self.handle_create_or_open(caller, &req_payload, out),
            Opcode::DeleteObject => self.handle_delete_object(caller, &req_payload, out),
            Opcode::ListObjects => self.handle_list_objects(caller, &req_payload, out),
            Opcode::CancelStream => self.handle_cancel_stream(conn_id, &req_payload, out),
            Opcode::BlobRoots => authorize_blob_roots(caller)
                .and_then(|()| self.handle_blob_roots(&req_payload, out)),
            Opcode::OpenObject => self.handle_open_object(caller, &req_payload, out),
            Opcode::ObjectScan => {
                self.handle_object_scan(caller, stale_ok, follower_read, &req_payload, out)
            }
            Opcode::GrantPresent => Err(DataError::InvalidArgument(
                "GrantPresent is answered by the connection that receives it".into(),
            )),

            Opcode::RingFetch => {
                self.handle_ring_fetch(conn_id, caller, flags, stream_id, &req_payload, out)
            }
            Opcode::RingSeek => self.handle_ring_seek(caller, flags, &req_payload, out),
            Opcode::RingStats => self.handle_ring_stats(caller, flags, &req_payload, out),

            Opcode::QueueGet => {
                let mut swept = false;
                let answer = self.handle_queue_get(
                    conn_id,
                    caller,
                    flags,
                    durable_flag,
                    stream_id,
                    &req_payload,
                    out,
                    &mut swept,
                );
                if swept {
                    UNLOGGED_EFFECT.set(true);
                    match answer {
                        Err(err) if !matches!(err, DataError::Timeout(_)) => {
                            out.clear();
                            Err(DataError::Timeout(format!(
                                "queue get failed after sweeping expired entries: {err}"
                            )))
                        }
                        other => other,
                    }
                } else {
                    answer
                }
            }
            Opcode::QueueAck => {
                self.handle_queue_ack(caller, flags, durable_flag, &req_payload, out)
            }
            Opcode::QueueNack => self.handle_queue_nack(caller, flags, &req_payload, out),
            Opcode::QueueStats => {
                self.handle_queue_stats(caller, flags, follower_read, &req_payload, out)
            }
            Opcode::QueuePeek => {
                self.handle_queue_peek(caller, flags, follower_read, &req_payload, out)
            }

            Opcode::DictGet => self.handle_dict_get(caller, flags, stale_ok, &req_payload, out),
            Opcode::DictPut => self.handle_dict_put(caller, flags, durable_flag, &req_payload, out),
            Opcode::DictDelete => {
                self.handle_dict_delete(caller, flags, durable_flag, &req_payload, out)
            }
            Opcode::DictCas => self.handle_dict_cas(caller, flags, durable_flag, &req_payload, out),
            Opcode::DictKeys => self.handle_dict_keys(caller, flags, stale_ok, &req_payload, out),
            Opcode::DictScan => self.handle_dict_scan(caller, flags, stale_ok, &req_payload, out),
            Opcode::DictTx => self.handle_dict_tx(caller, flags, durable_flag, &req_payload, out),
            Opcode::DictLen => self.handle_dict_len(caller, flags, stale_ok, &req_payload, out),
            Opcode::DictClear => {
                self.handle_dict_clear(caller, flags, durable_flag, &req_payload, out)
            }

            Opcode::CounterAdd => {
                self.handle_counter_add(caller, flags, durable_flag, &req_payload, out)
            }
            Opcode::CounterGet => {
                self.handle_counter_get(caller, flags, stale_ok, &req_payload, out)
            }
            Opcode::CounterSet => {
                self.handle_counter_set(caller, flags, durable_flag, &req_payload, out)
            }
            Opcode::CounterCas => {
                self.handle_counter_cas(caller, flags, durable_flag, &req_payload, out)
            }

            Opcode::LockAcquire => {
                self.handle_lock_acquire(conn_id, caller, flags, stream_id, &req_payload, out)
            }
            Opcode::LockRelease => self.handle_lock_release(caller, flags, &req_payload, out),
            Opcode::LockRenew => self.handle_lock_renew(caller, flags, &req_payload, out),
            Opcode::LockCheck => self.handle_lock_check(caller, flags, &req_payload, out),

            Opcode::FutureResolve => self.handle_future_resolve(caller, flags, &req_payload, out),
            Opcode::FutureAwait => {
                self.handle_future_await(conn_id, caller, flags, stream_id, &req_payload, out)
            }
            Opcode::FutureSubscribe => {
                self.handle_future_subscribe(conn_id, caller, flags, stream_id, &req_payload, out)
            }
            Opcode::FutureAckNotification => {
                self.handle_future_ack_notification(caller, flags, &req_payload, out)
            }

            Opcode::SyncDictDelta => self.handle_sync_dict_delta(caller, &req_payload, out),
            Opcode::SyncCounterDelta => self.handle_sync_counter_delta(caller, &req_payload, out),

            Opcode::RingAppend | Opcode::QueuePut => unreachable!(),
        };

        (res, req_payload)
    }

    // -----------------------------------------------------------------------
    // Pipelined Durable-Burst Coalescing (Local WAL Group-Commit Fast Path)
    // -----------------------------------------------------------------------

    /// Fast-path predicate deciding whether a complete buffered frame is eligible for
    /// pipelined durable-burst coalescing (single `wait_synced` across all buffered mutations).
    pub(crate) fn is_durable_burst_candidate(
        &self,
        opcode: Opcode,
        flags: u16,
        payload: &[u8],
    ) -> bool {
        if self.log.is_replicated()
            || self.shutdown.load(Ordering::Relaxed)
            || (flags & (FLAG_CANCEL | FLAG_GRANT)) != 0
        {
            return false;
        }
        if !matches!(
            opcode,
            Opcode::CounterAdd
                | Opcode::DictPut
                | Opcode::DictDelete
                | Opcode::RingAppend
                | Opcode::QueuePut
        ) {
            return false;
        }
        if (flags & FLAG_DURABLE) != 0 {
            return true;
        }
        if !self.any_durable_default.load(Ordering::Relaxed) || payload.len() < 8 {
            return false;
        }
        let object_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
        let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
        cat.by_id
            .get(&object_id)
            .is_some_and(|entry| entry.meta.durable_default)
    }

    /// Execute a burst of consecutive complete buffered durable frames sharing a single
    /// `wait_synced` barrier per pipeline wave while strictly preserving B3 (WAL poison),
    /// B4 (WAL-before-mutate + exact WAL-index apply order), and exact per-frame stream order.
    pub(crate) fn dispatch_durable_burst(
        &self,
        conn_id: u64,
        caller: Caller<'_>,
        frames: &mut Vec<BufferedBurstFrame>,
        out_results: &mut Vec<(FrameHeader, Result<Vec<u8>, DataError>)>,
    ) {
        out_results.clear();
        let n = frames.len();
        if n == 0 {
            return;
        }
        if !self.serving_ready.load(Ordering::Acquire) {
            for frame in frames.drain(..) {
                out_results.push((frame.hdr, Err(self.not_serving_error())));
            }
            return;
        }
        if self.shutdown.load(Ordering::Relaxed) {
            for frame in frames.drain(..) {
                out_results.push((
                    frame.hdr,
                    Err(DataError::Draining("server is shutting down".into())),
                ));
            }
            return;
        }

        let headers: Vec<FrameHeader> = frames.iter().map(|f| f.hdr).collect();
        let shared_outputs: SharedBurstOutputs = Arc::new(Mutex::new(vec![None; n]));
        let mut pending_run: Vec<PreparedBurstItem> = Vec::with_capacity(n);
        let mut pending_drains: Vec<PendingBurstDrain<'_>> = Vec::new();
        let mut max_sync_tok = 0u64;
        let mut sync_resp_writer = BinWriter::with_capacity(1024);

        let mut dispatch_sync = |slot_idx: usize, payload| {
            let hdr = headers[slot_idx];
            let (res, _) = self.dispatch_frame_for_caller(
                conn_id,
                caller,
                hdr.opcode,
                hdr.flags,
                hdr.stream_id,
                payload,
                &mut sync_resp_writer,
            );
            let outcome = res.map(|()| sync_resp_writer.as_slice().to_vec());
            shared_outputs.lock().unwrap_or_else(|e| e.into_inner())[slot_idx] = Some(outcome);
        };
        for (slot_idx, frame) in frames.drain(..).enumerate() {
            let has_pending = !pending_run.is_empty() || !pending_drains.is_empty();
            let prepared = self.prepare_burst_frame(caller, slot_idx, frame, has_pending);
            if pending_run.first().is_some_and(|first| match &prepared {
                BurstPrepareResult::Pipelineable(item) => {
                    first.entry.meta.object_id != item.entry.meta.object_id
                }
                BurstPrepareResult::FallbackSync(_) => true,
                BurstPrepareResult::ImmediateErr(..) => false,
            }) {
                self.enqueue_same_object_burst_run(
                    std::mem::take(&mut pending_run),
                    &shared_outputs,
                    &mut pending_drains,
                    &mut max_sync_tok,
                    &mut dispatch_sync,
                );
            }
            match prepared {
                BurstPrepareResult::Pipelineable(item) => pending_run.push(item),
                BurstPrepareResult::ImmediateErr(_hdr, err) => {
                    shared_outputs.lock().unwrap_or_else(|e| e.into_inner())[slot_idx] =
                        Some(Err(err));
                }
                BurstPrepareResult::FallbackSync(frame) => {
                    self.commit_burst_drains(
                        &mut pending_drains,
                        &mut max_sync_tok,
                        &shared_outputs,
                    );
                    dispatch_sync(slot_idx, frame.payload);
                }
            }
        }

        self.enqueue_same_object_burst_run(
            pending_run,
            &shared_outputs,
            &mut pending_drains,
            &mut max_sync_tok,
            &mut dispatch_sync,
        );
        self.commit_burst_drains(&mut pending_drains, &mut max_sync_tok, &shared_outputs);

        let mut outs = shared_outputs.lock().unwrap_or_else(|e| e.into_inner());
        out_results.reserve(n);
        for (hdr, slot) in headers.into_iter().zip(outs.iter_mut()) {
            let res = slot.take().unwrap_or_else(|| {
                Err(DataError::Timeout(
                    "durable burst did not finish applying".into(),
                ))
            });
            out_results.push((hdr, res));
        }
    }

    fn prepare_burst_frame(
        &self,
        caller: Caller<'_>,
        slot_idx: usize,
        frame: BufferedBurstFrame,
        has_pending: bool,
    ) -> BurstPrepareResult {
        let durable_flag = (frame.hdr.flags & FLAG_DURABLE) != 0;
        match frame.hdr.opcode {
            Opcode::CounterAdd => {
                let parsed = (|| -> Result<(u64, i64), DataError> {
                    let mut r = BinReader::new(&frame.payload);
                    let oid = r.read_u64()?;
                    let delta = r.read_i64()?;
                    r.finish()?;
                    Ok((oid, delta))
                })();
                let (object_id, delta) = match parsed {
                    Ok(p) => p,
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let entry = match self.lookup_object_kind(
                    caller,
                    object_id,
                    ObjectKind::Counter,
                    Opcode::CounterAdd,
                ) {
                    Ok(e) => e,
                    Err(_) if has_pending => return BurstPrepareResult::FallbackSync(frame),
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let durable = durable_flag || entry.meta.durable_default;
                if !durable || entry.is_remote_global(&self.cfg.region_name) {
                    return BurstPrepareResult::FallbackSync(frame);
                }
                let PrimitiveBody::Counter(counter) = &entry.body else {
                    unreachable!()
                };
                // A synchronous add finishes before the next frame looks up its object.
                if !counter.is_safe_to_pipeline_add(delta) {
                    return BurstPrepareResult::FallbackSync(frame);
                }
                BurstPrepareResult::Pipelineable(PreparedBurstItem {
                    slot_idx,
                    entry,
                    action: BurstOpAction::CounterAdd {
                        delta,
                        payload: frame.payload,
                    },
                })
            }
            Opcode::DictPut => {
                type RawDictPut = (u64, Vec<(Vec<u8>, Vec<u8>)>);
                let parsed = (|| -> Result<RawDictPut, DataError> {
                    let mut r = BinReader::new(&frame.payload);
                    let oid = r.read_u64()?;
                    let count = r.read_checked_count(8)?;
                    let mut raw_pairs = Vec::with_capacity(count);
                    for _ in 0..count {
                        let k = r.read_bytes_slice()?;
                        let v = r.read_bytes_slice()?;
                        if k.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN
                            || v.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN
                        {
                            return Err(DataError::InvalidArgument(format!(
                                "DictPut entry exceeds max single-item size {MAX_SINGLE_ITEM_PAYLOAD_LEN}"
                            )));
                        }
                        raw_pairs.push((k.to_vec(), v.to_vec()));
                    }
                    r.finish()?;
                    Ok((oid, raw_pairs))
                })();
                let (object_id, raw_pairs) = match parsed {
                    Ok(p) => p,
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let entry = match self.lookup_object_kind(
                    caller,
                    object_id,
                    ObjectKind::Dict,
                    Opcode::DictPut,
                ) {
                    Ok(e) => e,
                    Err(_) if has_pending => return BurstPrepareResult::FallbackSync(frame),
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let durable = durable_flag || entry.meta.durable_default;
                if !durable || entry.is_remote_global(&self.cfg.region_name) || raw_pairs.is_empty()
                {
                    return BurstPrepareResult::FallbackSync(frame);
                }
                let mut pairs = Vec::with_capacity(raw_pairs.len());
                for (k, v) in raw_pairs {
                    match self.spiller.store_owned(v) {
                        Ok(sv) => pairs.push((k, sv)),
                        Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                    }
                }
                let now_ms = self.clock.now_ms();
                BurstPrepareResult::Pipelineable(PreparedBurstItem {
                    slot_idx,
                    entry,
                    action: BurstOpAction::DictPut { pairs, now_ms },
                })
            }
            Opcode::DictDelete => {
                let parsed = (|| -> Result<(u64, Vec<Vec<u8>>), DataError> {
                    let mut r = BinReader::new(&frame.payload);
                    let oid = r.read_u64()?;
                    let count = r.read_checked_count(4)?;
                    let mut keys = Vec::with_capacity(count);
                    for _ in 0..count {
                        keys.push(r.read_bytes_vec()?);
                    }
                    r.finish()?;
                    Ok((oid, keys))
                })();
                let (object_id, keys) = match parsed {
                    Ok(p) => p,
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let entry = match self.lookup_object_kind(
                    caller,
                    object_id,
                    ObjectKind::Dict,
                    Opcode::DictDelete,
                ) {
                    Ok(e) => e,
                    Err(_) if has_pending => return BurstPrepareResult::FallbackSync(frame),
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let durable = durable_flag || entry.meta.durable_default;
                if !durable || entry.is_remote_global(&self.cfg.region_name) || keys.is_empty() {
                    return BurstPrepareResult::FallbackSync(frame);
                }
                let now_ms = self.clock.now_ms();
                BurstPrepareResult::Pipelineable(PreparedBurstItem {
                    slot_idx,
                    entry,
                    action: BurstOpAction::DictDelete { keys, now_ms },
                })
            }
            Opcode::RingAppend => {
                let parsed = (|| -> Result<(u64, Vec<(u32, u32)>), DataError> {
                    let mut r = BinReader::new(&frame.payload);
                    let oid = r.read_u64()?;
                    let count = r.read_checked_count(4)?;
                    let mut spans = Vec::with_capacity(count);
                    for _ in 0..count {
                        spans.push(r.read_bytes_span()?);
                    }
                    r.finish()?;
                    Ok((oid, spans))
                })();
                let (object_id, spans) = match parsed {
                    Ok(p) => p,
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let entry = match self.lookup_object_kind(
                    caller,
                    object_id,
                    ObjectKind::Ring,
                    Opcode::RingAppend,
                ) {
                    Ok(e) => e,
                    Err(_) if has_pending => return BurstPrepareResult::FallbackSync(frame),
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let durable = durable_flag || entry.meta.durable_default;
                if !durable || entry.is_remote_global(&self.cfg.region_name) || spans.is_empty() {
                    return BurstPrepareResult::FallbackSync(frame);
                }
                let (stored_res, _recycled) = self.store_batch_spans(frame.payload, &spans);
                let stored = match stored_res {
                    Ok(s) => s,
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                BurstPrepareResult::Pipelineable(PreparedBurstItem {
                    slot_idx,
                    entry,
                    action: BurstOpAction::RingAppend { stored },
                })
            }
            Opcode::QueuePut => {
                let ParsedQueuePut {
                    object_id,
                    max_wait_ms,
                    spans,
                } = match parse_queue_put_payload(&frame.payload) {
                    Ok(p) => p,
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let entry = match self.lookup_object_kind(
                    caller,
                    object_id,
                    ObjectKind::Queue,
                    Opcode::QueuePut,
                ) {
                    Ok(e) => e,
                    Err(_) if has_pending => return BurstPrepareResult::FallbackSync(frame),
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let durable = durable_flag || entry.meta.durable_default;
                if !durable || entry.is_remote_global(&self.cfg.region_name) || spans.is_empty() {
                    return BurstPrepareResult::FallbackSync(frame);
                }
                let (stored_res, _recycled) = self.store_batch_spans(frame.payload, &spans);
                let stored = match stored_res {
                    Ok(s) => s,
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                BurstPrepareResult::Pipelineable(PreparedBurstItem {
                    slot_idx,
                    entry,
                    action: BurstOpAction::QueuePut {
                        max_wait_ms,
                        stored,
                    },
                })
            }
            _ => BurstPrepareResult::FallbackSync(frame),
        }
    }

    fn burst_gate<'e>(
        &self,
        entry: &'e ObjectEntry,
        pending_drains: &mut Vec<PendingBurstDrain<'_>>,
        max_sync_tok: &mut u64,
        outputs: &SharedBurstOutputs,
    ) -> Result<MutexGuard<'e, DurableGate>, DataError> {
        self.durable_gate_with(entry, || {
            if !pending_drains.is_empty() {
                match self.timed_gate_wait(|| entry.durable_gate.try_lock()) {
                    Ok(gate) => return gate,
                    Err(std::sync::TryLockError::Poisoned(e)) => return e.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        // Even distinct gates can form a cycle through another burst's slots.
                        self.commit_burst_drains(pending_drains, max_sync_tok, outputs);
                        #[cfg(test)]
                        if let Some(hook) = self.before_blocking_burst_gate.get() {
                            hook(entry.meta.object_id);
                        }
                    }
                }
            }
            self.lock_gate(entry)
        })
    }

    fn enqueue_same_object_burst_run<'a>(
        &'a self,
        run: Vec<PreparedBurstItem>,
        shared_outputs: &SharedBurstOutputs,
        pending_drains: &mut Vec<PendingBurstDrain<'a>>,
        max_sync_tok: &mut u64,
        dispatch_sync: &mut impl FnMut(usize, Vec<u8>),
    ) {
        if run.is_empty() {
            return;
        }
        let entry = Arc::clone(&run[0].entry);
        let object_id = entry.meta.object_id;
        #[cfg(test)]
        if let Some(hook) = self.before_burst_or_add_gate.get() {
            hook(object_id, !pending_drains.is_empty());
        }
        let inline = self.inline_wal_values();

        enum ApplyTask {
            CounterAdd {
                slot_idx: usize,
                delta: i64,
            },
            DictPut {
                slot_idx: usize,
                pairs: Vec<(Vec<u8>, StoredValue)>,
                now_ms: u64,
            },
            DictDelete {
                slot_idx: usize,
                keys: Vec<Vec<u8>>,
                now_ms: u64,
            },
            RingAppend {
                slot_idx: usize,
                stored: Vec<StoredValue>,
            },
            QueuePut {
                slot_idx: usize,
                first_seq: u64,
                expire_at_ms: u64,
                stored: Vec<StoredValue>,
            },
            QueueExpire {
                guard: OwnedExpireFlushGuard,
            },
        }

        let slot_indices: Vec<_> = run.iter().map(|item| item.slot_idx).collect();
        let mut acquire_gate =
            || match self.burst_gate(&entry, pending_drains, max_sync_tok, shared_outputs) {
                Ok(gate) => Some(gate),
                Err(err) => {
                    let mut outs = shared_outputs.lock().unwrap_or_else(|e| e.into_inner());
                    for &idx in &slot_indices {
                        outs[idx] = Some(Err(err.clone()));
                    }
                    None
                }
            };
        // Queues reserve sequence numbers during encoding. Dicts and rings encode outside the gate.
        let mut maybe_gate = None;
        if matches!(
            entry.body,
            PrimitiveBody::Counter(_) | PrimitiveBody::Queue(_)
        ) {
            let Some(gate) = acquire_gate() else { return };
            // All deltas met the cap. At 64 frames per slot and at most 65536 slots
            // including this one, their combined magnitude is at most 2^58.
            if let PrimitiveBody::Counter(counter) = &entry.body
                && !counter
                    .is_safe_to_pipeline_add_with_pending(0, entry.pending_applies.pending_count())
            {
                drop(gate);
                self.commit_burst_drains(pending_drains, max_sync_tok, shared_outputs);
                for item in run {
                    let BurstOpAction::CounterAdd { payload, .. } = item.action else {
                        unreachable!()
                    };
                    dispatch_sync(item.slot_idx, payload);
                }
                return;
            }
            maybe_gate = Some(gate);
        }
        let mut wal_payloads = Vec::with_capacity(if entry.meta.kind == ObjectKind::Counter {
            1
        } else {
            run.len()
        });
        let mut slot_record_indices: Vec<(usize, usize)> = Vec::with_capacity(run.len());
        let mut apply_tasks = Vec::with_capacity(run.len());
        let mut pending_counter_delta: Option<i64> = None;
        let flush_counter_delta = |pending: &mut Option<i64>, out: &mut Vec<Vec<u8>>| {
            if let Some(d) = pending.take() {
                out.push(encode_counter_add_wal(object_id, d));
            }
        };

        for item in run {
            match item.action {
                BurstOpAction::CounterAdd { delta, .. } => {
                    apply_tasks.push(ApplyTask::CounterAdd {
                        slot_idx: item.slot_idx,
                        delta,
                    });
                    // Regional counters keep separate positive and negative totals, so only
                    // same-sign deltas may share one WAL record.
                    match pending_counter_delta {
                        None => pending_counter_delta = Some(delta),
                        Some(acc) => {
                            let same_sign = (acc < 0) == (delta < 0);
                            if let Some(sum) = acc.checked_add(delta).filter(|_| same_sign) {
                                pending_counter_delta = Some(sum);
                            } else {
                                flush_counter_delta(&mut pending_counter_delta, &mut wal_payloads);
                                pending_counter_delta = Some(delta);
                            }
                        }
                    }
                    slot_record_indices.push((item.slot_idx, wal_payloads.len()));
                    continue;
                }
                other => {
                    flush_counter_delta(&mut pending_counter_delta, &mut wal_payloads);
                    let encode_res: Result<(Vec<u8>, ApplyTask), DataError> = match other {
                        BurstOpAction::CounterAdd { .. } => unreachable!(),
                        BurstOpAction::DictPut { pairs, now_ms } => {
                            let mut w = BinWriter::with_capacity(32 + pairs.len() * 32);
                            w.write_u8(WAL_CMD_DICT_PUT);
                            w.write_u64(object_id);
                            w.write_u64(now_ms);
                            w.write_u32(pairs.len() as u32);
                            let mut enc_err = None;
                            for (k, v) in &pairs {
                                w.write_bytes(k);
                                if let Err(e) = self.spiller.encode_wal_value(v, inline, &mut w) {
                                    enc_err = Some(e);
                                    break;
                                }
                            }
                            match enc_err {
                                Some(e) => Err(e),
                                None => Ok((
                                    w.into_vec(),
                                    ApplyTask::DictPut {
                                        slot_idx: item.slot_idx,
                                        pairs,
                                        now_ms,
                                    },
                                )),
                            }
                        }
                        BurstOpAction::DictDelete { keys, now_ms } => {
                            let mut w = BinWriter::with_capacity(24 + keys.len() * 16);
                            w.write_u8(WAL_CMD_DICT_DELETE);
                            w.write_u64(object_id);
                            w.write_u64(now_ms);
                            w.write_u32(keys.len() as u32);
                            for k in &keys {
                                w.write_bytes(k);
                            }
                            Ok((
                                w.into_vec(),
                                ApplyTask::DictDelete {
                                    slot_idx: item.slot_idx,
                                    keys,
                                    now_ms,
                                },
                            ))
                        }
                        BurstOpAction::RingAppend { stored } => {
                            let mut w = BinWriter::with_capacity(32 + stored.len() * 32);
                            w.write_u8(WAL_CMD_RING_APPEND);
                            w.write_u64(object_id);
                            w.write_u32(stored.len() as u32);
                            let mut enc_err = None;
                            for v in &stored {
                                if let Err(e) = self.spiller.encode_wal_value(v, inline, &mut w) {
                                    enc_err = Some(e);
                                    break;
                                }
                            }
                            match enc_err {
                                Some(e) => Err(e),
                                None => Ok((
                                    w.into_vec(),
                                    ApplyTask::RingAppend {
                                        slot_idx: item.slot_idx,
                                        stored,
                                    },
                                )),
                            }
                        }
                        BurstOpAction::QueuePut {
                            max_wait_ms,
                            stored,
                        } => {
                            let PrimitiveBody::Queue(ref queue) = entry.body else {
                                unreachable!();
                            };
                            match queue.try_reserve_put(
                                stored.len() as u64,
                                max_wait_ms,
                                self.clock.now_ms(),
                            ) {
                                Err(e) => Err(e),
                                Ok((first_seq, expire_at_ms)) => {
                                    let mut w = BinWriter::with_capacity(48 + stored.len() * 32);
                                    w.write_u8(WAL_CMD_QUEUE_PUT_V2);
                                    w.write_u64(object_id);
                                    w.write_u64(first_seq);
                                    w.write_u64(expire_at_ms);
                                    w.write_u32(stored.len() as u32);
                                    let mut enc_err = None;
                                    for v in &stored {
                                        if let Err(e) =
                                            self.spiller.encode_wal_value(v, inline, &mut w)
                                        {
                                            enc_err = Some(e);
                                            break;
                                        }
                                    }
                                    match enc_err {
                                        Some(e) => Err(e),
                                        None => Ok((
                                            w.into_vec(),
                                            ApplyTask::QueuePut {
                                                slot_idx: item.slot_idx,
                                                first_seq,
                                                expire_at_ms,
                                                stored,
                                            },
                                        )),
                                    }
                                }
                            }
                        }
                    };
                    match encode_res {
                        Ok((wal_rec, task)) => {
                            let rec_idx = wal_payloads.len();
                            wal_payloads.push(wal_rec);
                            apply_tasks.push(task);
                            slot_record_indices.push((item.slot_idx, rec_idx));
                        }
                        Err(err) => {
                            drop(maybe_gate);
                            let mut outs = shared_outputs.lock().unwrap_or_else(|e| e.into_inner());
                            for sidx in slot_indices {
                                outs[sidx] = Some(Err(err.clone()));
                            }
                            return;
                        }
                    }
                }
            }
        }
        flush_counter_delta(&mut pending_counter_delta, &mut wal_payloads);
        if let PrimitiveBody::Queue(ref queue) = entry.body {
            let last = wal_payloads
                .last_mut()
                .expect("a queue burst contains a put");
            let expire_seqs =
                queue.try_claim_pending_expired_seqs(piggyback_expiry_limit(last.len()), &[]);
            if !expire_seqs.is_empty() {
                *last = queue_wal_with_expiry(std::mem::take(last), &expire_seqs);
                apply_tasks.push(ApplyTask::QueueExpire {
                    guard: OwnedExpireFlushGuard::new(Arc::clone(&entry), expire_seqs),
                });
            }
        }

        let Some(_gate) = maybe_gate.or_else(acquire_gate) else {
            return;
        };
        if let Err(err) = self.ensure_object_logged(&entry) {
            drop(_gate);
            let mut outs = shared_outputs.lock().unwrap_or_else(|e| e.into_inner());
            for slot_idx in slot_indices {
                outs[slot_idx] = Some(Err(err.clone()));
            }
            return;
        }

        let clock = Arc::clone(&self.clock);
        let reaper = Arc::clone(&self.reaper);
        let entry_arc = Arc::clone(&entry);
        let run_apply = move |entry_ref: &ObjectEntry,
                              tasks: Vec<ApplyTask>,
                              outputs: &BurstOutputSlots| {
            let mut results = Vec::with_capacity(tasks.len());
            let mut enc = BinWriter::with_capacity(32);
            for task in tasks {
                enc.clear();
                match task {
                    ApplyTask::CounterAdd { slot_idx, delta } => {
                        let PrimitiveBody::Counter(ref counter) = entry_ref.body else {
                            unreachable!();
                        };
                        let r = counter.add(delta).map(|val| {
                            enc.write_i64(val);
                            enc.as_slice().to_vec()
                        });
                        results.push((
                            slot_idx,
                            r.map_err(|err| entry_ref.logged_counter_error(false, err)),
                        ));
                    }
                    ApplyTask::DictPut {
                        slot_idx,
                        pairs,
                        now_ms,
                    } => {
                        let PrimitiveBody::Dict(ref dict) = entry_ref.body else {
                            unreachable!();
                        };
                        let (version, written) = dict.put_batch(pairs, now_ms);
                        enc.write_u64(version);
                        enc.write_u32(written);
                        results.push((slot_idx, Ok(enc.as_slice().to_vec())));
                    }
                    ApplyTask::DictDelete {
                        slot_idx,
                        keys,
                        now_ms,
                    } => {
                        let PrimitiveBody::Dict(ref dict) = entry_ref.body else {
                            unreachable!();
                        };
                        let (deleted, version) = dict.delete_batch(&keys, now_ms);
                        enc.write_u32(deleted);
                        enc.write_u64(version);
                        results.push((slot_idx, Ok(enc.as_slice().to_vec())));
                    }
                    ApplyTask::RingAppend { slot_idx, stored } => {
                        let PrimitiveBody::Ring(ref ring) = entry_ref.body else {
                            unreachable!();
                        };
                        let resp = ring.append_batch(stored);
                        enc.write_u64(resp.first_seq);
                        enc.write_u64(resp.last_seq);
                        enc.write_u64(resp.tail_seq);
                        results.push((slot_idx, Ok(enc.as_slice().to_vec())));
                    }
                    ApplyTask::QueuePut {
                        slot_idx,
                        first_seq,
                        expire_at_ms,
                        stored,
                    } => {
                        let PrimitiveBody::Queue(ref queue) = entry_ref.body else {
                            unreachable!();
                        };
                        let had_items = !stored.is_empty();
                        let resp =
                            queue.commit_put_batch(first_seq, expire_at_ms, stored, clock.as_ref());
                        if expire_at_ms > 0 && had_items {
                            reaper.register_leader(&entry_arc);
                        }
                        enc.write_u64(resp.first_seq);
                        enc.write_u64(resp.last_seq);
                        enc.write_u64(resp.backlog);
                        results.push((slot_idx, Ok(enc.as_slice().to_vec())));
                    }
                    ApplyTask::QueueExpire { guard } => {
                        guard.commit();
                    }
                }
            }
            let mut outs = outputs.lock().unwrap_or_else(|e| e.into_inner());
            for (slot_idx, res) in results {
                outs[slot_idx] = Some(res);
            }
        };

        let enqueue_res = if wal_payloads.len() == 1 {
            self.log
                .append_enqueue(&wal_payloads[0])
                .map_err(crate::log::BatchEnqueueError::all)
        } else {
            self.log
                .append_batch_enqueue(&wal_payloads)
                .map(|(indices, tok)| (*indices.last().expect("non-empty burst run"), tok))
        };

        match enqueue_res {
            Ok((_last_wal_idx, sync_tok)) => {
                if sync_tok == 0 && entry.pending_applies.pending_count() == 0 {
                    entry
                        .pending_applies
                        .apply(|| run_apply(&entry, apply_tasks, shared_outputs));
                    drop(_gate);
                    return;
                }
                *max_sync_tok = (*max_sync_tok).max(sync_tok);
                let entry_clone = Arc::clone(&entry);
                let outputs_clone = Arc::clone(shared_outputs);
                let applied = Arc::new(AtomicBool::new(false));
                let applied_writer = Arc::clone(&applied);
                let order_key = entry.pending_applies.enqueue(
                    sync_tok,
                    0,
                    Box::new(move || {
                        run_apply(&entry_clone, apply_tasks, &outputs_clone);
                        applied_writer.store(true, Ordering::Release);
                    }),
                );
                let order_key = match order_key {
                    Ok(key) => key,
                    Err(err) => {
                        let mut outputs = shared_outputs.lock().unwrap_or_else(|e| e.into_inner());
                        for index in slot_indices {
                            outputs[index] = Some(Err(err.clone()));
                        }
                        return;
                    }
                };
                let reservation = ApplyReservation {
                    service: self,
                    queue: Cow::Owned(entry.pending_applies.clone()),
                    order_key,
                    submitted: Some(sync_tok),
                    armed: true,
                };
                if sync_tok == 0 {
                    entry
                        .pending_applies
                        .mark_and_drain_nonblocking(order_key, true);
                }
                drop(_gate);
                pending_drains.push(PendingBurstDrain {
                    reservation,
                    sync_tok,
                    applied,
                    slots: slot_indices,
                });
            }
            Err(err) => {
                drop(_gate);
                let mut outs = shared_outputs.lock().unwrap_or_else(|e| e.into_inner());
                for (slot_idx, rec_idx) in slot_record_indices {
                    outs[slot_idx] = Some(Err(err.error_for_record(rec_idx)));
                }
            }
        }
    }

    fn commit_burst_drains(
        &self,
        pending_drains: &mut Vec<PendingBurstDrain<'_>>,
        max_sync_tok: &mut u64,
        shared_outputs: &SharedBurstOutputs,
    ) {
        if pending_drains.is_empty() {
            *max_sync_tok = 0;
            return;
        }
        let sync_res = self.log.wait_synced(*max_sync_tok);
        *max_sync_tok = 0;
        // After a failed sync, runs whose own token was already durable still succeed, and
        // every other run is told the outcome of its own token, not of the newest one.
        let synced_opt = self.log.synced_token();
        let mut failed_slots = Vec::new();
        let mut need_wait = Vec::new();
        for mut drain in pending_drains.drain(..) {
            if drain.applied.load(Ordering::Acquire) {
                drain.reservation.armed = false;
                continue;
            }
            let own_err = match sync_res {
                Err(_) if !synced_opt.is_some_and(|t| t >= drain.sync_tok) => {
                    self.log.wait_synced(drain.sync_tok).err()
                }
                _ => None,
            };
            let reservation = &drain.reservation;
            let done = if let Some(err) = own_err {
                failed_slots.extend(drain.slots.into_iter().map(|slot| (slot, err.clone())));
                reservation
                    .queue
                    .mark_and_drain_nonblocking(reservation.order_key, false)
            } else if let Some(synced_tok) = synced_opt {
                reservation
                    .queue
                    .drain_synced(reservation.order_key, synced_tok.max(drain.sync_tok))
            } else {
                reservation
                    .queue
                    .mark_and_drain_nonblocking(reservation.order_key, true)
            };
            drain.reservation.armed = false;
            if !done && !drain.applied.load(Ordering::Acquire) {
                need_wait.push(drain.reservation);
            }
        }
        for reservation in need_wait {
            reservation.queue.wait_drained(reservation.order_key);
        }
        if !failed_slots.is_empty() {
            let mut outs = shared_outputs.lock().unwrap_or_else(|e| e.into_inner());
            for (slot_idx, err) in failed_slots {
                outs[slot_idx].get_or_insert(Err(err));
            }
        }
    }

    // -----------------------------------------------------------------------
    // Forwarding helper for Global objects whose home_region != local region
    // -----------------------------------------------------------------------

    fn check_region_forward(home_region: &str) -> Result<(), DataError> {
        if JOB_CALLER.get().is_some() {
            return Err(DataError::Unauthorized(format!(
                "a grant cannot be used across regions yet (home region '{home_region}')"
            )));
        }
        Ok(())
    }

    fn forward_object_op(
        &self,
        entry: &ObjectEntry,
        opcode: Opcode,
        flags: u16,
        req_payload: &[u8],
    ) -> Result<Vec<u8>, DataError> {
        Self::check_region_forward(&entry.meta.home_region)?;
        let remote_id = entry.meta.remote_object_id.ok_or_else(|| {
            DataError::InternalError("missing remote_object_id for global proxy".into())
        })?;
        if req_payload.len() < 8 {
            return Err(DataError::InvalidFrame(
                "payload shorter than object_id".into(),
            ));
        }
        let mut rewritten = req_payload.to_vec();
        rewritten[0..8].copy_from_slice(&remote_id.to_le_bytes());
        FORWARDED.set(true);
        let res =
            self.remote_regions
                .forward_raw(&entry.meta.home_region, opcode, flags, &rewritten);
        if is_replicated_mutating_opcode(opcode)
            && (res.is_ok() || res.as_ref().is_err_and(DataError::outcome_unknown))
        {
            PROPOSED.set(true);
        }
        let (_hdr, resp) = res?;
        Ok(resp)
    }

    // -----------------------------------------------------------------------
    // Control / Session / Catalog (0x00xx)
    // -----------------------------------------------------------------------

    fn handle_hello(&self, payload: &[u8], out: &mut BinWriter) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let min_ver = r.read_u16()?;
        let max_ver = r.read_u16()?;
        let _client_name = r.read_str_slice()?;
        r.finish()?;

        let negotiated = negotiate_data_version(min_ver, max_ver).ok_or_else(|| {
            DataError::InvalidFrame(format!(
                "incompatible RVDT protocol version range [{min_ver}..={max_ver}] (server supports {DATA_PROTO_VERSION})"
            ))
        })?;
        out.write_u16(negotiated);
        out.write_u32(self.cfg.region_id);
        out.write_str(&self.cfg.region_name);
        out.write_u64(self.cfg.server_id);
        out.write_u32(MAX_DATA_FRAME_LEN);
        Ok(())
    }

    fn handle_ping(&self, payload: &[u8], out: &mut BinWriter) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let nonce = r.read_u64()?;
        r.finish()?;
        out.write_u64(nonce);
        out.write_u64(self.clock.now_ms());
        Ok(())
    }

    fn record_next_session_id_floor(&self, next: u64) {
        self.min_next_session_id.fetch_max(next, Ordering::AcqRel);
    }

    fn handle_open_session(&self, payload: &[u8], out: &mut BinWriter) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let ttl_ms = r.read_u64()?;
        let label = r.read_string()?;
        r.finish()?;
        let now_ms = self.clock.now_ms();
        if self.log.is_replicated() {
            let (sid, ttl_ms, exp) = self
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reserve(ttl_ms, now_ms);
            self.record_next_session_id_floor(sid.saturating_add(1));
            let mut w = BinWriter::with_capacity(32 + label.len());
            w.write_u8(WAL_CMD_SESSION_OPEN);
            w.write_u64(sid);
            w.write_u64(ttl_ms);
            w.write_u64(exp);
            w.write_str(&label);
            self.commit_wal_bytes(w.as_slice())?;
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(sid, ttl_ms, exp, label);
            out.write_u64(sid);
            out.write_u64(exp);
            return Ok(());
        }

        // Fast path: allocator is within the block already covered by a committed floor record.
        {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if sessions.next_session_id() < sessions.local_id_ceiling() {
                let (sid, exp) = sessions.open(ttl_ms, label, now_ms);
                self.record_next_session_id_floor(sid.saturating_add(1));
                out.write_u64(sid);
                out.write_u64(exp);
                return Ok(());
            }
        }

        // Slow path: reserve the next block of session IDs durably before handing out an ID.
        let _floor_gate = self
            .local_session_floor_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        loop {
            let floor = {
                let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                if sessions.next_session_id() < sessions.local_id_ceiling() {
                    let (sid, exp) = sessions.open(ttl_ms, label, now_ms);
                    self.record_next_session_id_floor(sid.saturating_add(1));
                    out.write_u64(sid);
                    out.write_u64(exp);
                    return Ok(());
                }
                let next = sessions.next_session_id();
                let floor = next.saturating_add(LOCAL_SESSION_ID_FLOOR_STRIDE);
                if floor <= next {
                    return Err(DataError::InternalError(
                        "session ID space exhausted".into(),
                    ));
                }
                floor
            };
            let mut w = BinWriter::with_capacity(9);
            w.write_u8(WAL_CMD_SESSION_ID_FLOOR);
            w.write_u64(floor);
            self.commit_wal_bytes(w.as_slice())?;
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .raise_local_id_ceiling(floor);
        }
    }

    fn handle_session_open_fenced(
        &self,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let ttl_ms = r.read_u64()?;
        let job_shard_u32 = r.read_u32()?;
        let job_seq = r.read_u64()?;
        let fence = JobFence {
            incarnation: r.read_u64()?,
            epoch: r.read_u64()?,
        };
        r.finish()?;

        let job_shard = u16::try_from(job_shard_u32).map_err(|_| {
            DataError::InvalidArgument(format!("job_shard {job_shard_u32} exceeds u16::MAX"))
        })?;
        let job_id = JobId::new(job_shard, job_seq);

        let _lifecycle = self
            .session_lifecycle_gate
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let _view = self.serving_fences()?;
        let cell = self.fence_cell(job_id);
        let _order = cell.order.write().unwrap_or_else(|e| e.into_inner());
        let now_ms = self.clock.now_ms();
        let (sid, eff_ttl_ms, exp, superseded_oids) = {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(highest) = sessions.highest_fence(job_id)
                && fence < highest
            {
                return Err(DataError::FencingTokenStale(format!(
                    "{job_id} {fence} < active {highest}"
                )));
            }
            let superseded_oids = sessions.superseded_ephemeral_objects(job_id, fence);
            let (sid, eff_ttl_ms, exp) = sessions.reserve(ttl_ms, now_ms);
            (sid, eff_ttl_ms, exp, superseded_oids)
        };
        self.record_next_session_id_floor(sid.saturating_add(1));
        let entries = self.catalog_entries(&superseded_oids);

        // WAL-before-mutate: persist the epoch advance + revocation record before mutating
        // in-memory sessions, ephemeral objects, or LeaseEngine lock state.
        let mut w = BinWriter::with_capacity(64);
        w.write_u8(WAL_CMD_SESSION_OPEN_FENCED);
        w.write_u64(sid);
        w.write_u64(eff_ttl_ms);
        w.write_u64(exp);
        w.write_u16(job_id.shard);
        w.write_u64(job_id.sequence);
        w.write_u64(fence.incarnation);
        w.write_u64(fence.epoch);
        w.write_u64(now_ms);
        let index = match self.commit_wal_bytes(w.as_slice()) {
            Ok(index) => index,
            Err(err) => {
                if err.outcome_unknown() {
                    for entry in &entries {
                        entry.retire_if_live(Retirement::DeleteUnconfirmed);
                    }
                }
                if matches!(err, DataError::Timeout(_)) {
                    self.mark_fence_unconfirmed(&cell, job_id, fence);
                }
                return Err(err);
            }
        };

        self.apply_session_open_fenced(sid, eff_ttl_ms, exp, (job_id, fence, &cell), index, now_ms);

        out.write_u64(sid);
        out.write_u64(exp);
        Ok(())
    }

    fn apply_session_open_fenced(
        &self,
        session_id: u64,
        ttl_ms: u64,
        expires_at_ms: u64,
        (job_id, fence, cell): (JobId, JobFence, &FenceCell),
        raised_at: u64,
        now_ms: u64,
    ) {
        let (revoked, rose) = {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let revoked = sessions.revoke_superseded_sessions_owned(job_id, fence);
            let rose = sessions.raise_fence(job_id, fence, raised_at);
            sessions.insert_fenced(session_id, ttl_ms, expires_at_ms, job_id, fence);
            (revoked, rose)
        };
        self.record_next_session_id_floor(session_id.saturating_add(1));
        if rose {
            cell.moved();
        }
        self.drop_revoked(revoked, now_ms);
    }

    /// Raises `job_id`'s serving fence locally without marking it committed, after an ambiguous
    /// fence-raise append error (`Timeout`). Any lower placement is refused immediately, while a
    /// retry of the same pair must still commit the raise record before succeeding.
    fn mark_fence_unconfirmed(&self, cell: &FenceCell, job_id: JobId, fence: JobFence) {
        let moved = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .raise_fence_unconfirmed(job_id, fence);
        if moved {
            cell.moved();
        }
    }

    /// Raises `job_id`'s fence without opening a session, revoking what a fenced open would.
    fn apply_fence_raise(
        &self,
        cell: &FenceCell,
        job_id: JobId,
        fence: JobFence,
        raised_at: u64,
        now_ms: u64,
    ) {
        let (revoked, rose) = {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let revoked = sessions.revoke_superseded_sessions_owned(job_id, fence);
            (revoked, sessions.raise_fence(job_id, fence, raised_at))
        };
        if rose {
            cell.moved();
        }
        self.drop_revoked(revoked, now_ms);
    }

    fn drop_revoked(&self, revoked: crate::catalog::RevokedSessions, now_ms: u64) {
        let crate::catalog::RevokedSessions {
            ephemeral_oids,
            held_locks,
        } = revoked;
        if !ephemeral_oids.is_empty() {
            let mut removed = Vec::with_capacity(ephemeral_oids.len());
            {
                let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
                for (owner_sid, oid) in ephemeral_oids {
                    if cat
                        .by_id
                        .get(&oid)
                        .is_some_and(|e| e.meta.ephemeral && e.meta.session_id == owner_sid)
                    {
                        let entry = cat.by_id.remove(&oid).unwrap();
                        removed.push(entry);
                    }
                }
            }
            for e in &removed {
                self.reaper.retire(e);
                e.retire_deleted();
                e.close_and_wake();
            }
        }
        self.release_session_locks(held_locks, now_ms);
    }

    fn release_session_locks(&self, held_locks: Vec<(u64, String, u64)>, now_ms: u64) {
        if held_locks.is_empty() {
            return;
        }
        let entries: Vec<(Arc<ObjectEntry>, String, u64)> = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            held_locks
                .into_iter()
                .filter_map(|(oid, holder_id, token)| {
                    cat.by_id.get(&oid).cloned().map(|e| (e, holder_id, token))
                })
                .collect()
        };
        for (entry, holder_id, token) in entries {
            if let PrimitiveBody::Lock(ref lock) = entry.body {
                lock.force_release_holder(&holder_id, token, now_ms);
            }
        }
    }

    fn handle_heartbeat_session(
        &self,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let session_id = r.read_u64()?;
        let ttl_ms = r.read_u64()?;
        r.finish()?;
        let _lifecycle = self
            .session_lifecycle_gate
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let now_ms = self.clock.now_ms();
        let (ttl_ms, exp) = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .renewal(session_id, ttl_ms, now_ms)?;
        if self.log.is_replicated() {
            let mut w = BinWriter::with_capacity(32);
            w.write_u8(WAL_CMD_SESSION_HEARTBEAT);
            w.write_u64(session_id);
            w.write_u64(ttl_ms);
            w.write_u64(exp);
            self.commit_wal_bytes(w.as_slice())?;
        }
        let exp = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_expiry(session_id, ttl_ms, exp);
        if exp == 0 {
            return Err(DataError::NotFound(format!(
                "session {session_id} not found"
            )));
        }
        out.write_u64(exp);
        Ok(())
    }

    fn handle_close_session(&self, payload: &[u8], out: &mut BinWriter) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let session_id = r.read_u64()?;
        r.finish()?;
        let reaped = self.close_session(session_id)?;
        out.write_u32(reaped);
        Ok(())
    }

    fn enter_session_close(&self) -> SessionCloseGuard<'_> {
        let read = self
            .session_close_gate
            .read()
            .unwrap_or_else(|e| e.into_inner());
        self.pending_session_closes.fetch_add(1, Ordering::Release);
        SessionCloseGuard {
            pending: &self.pending_session_closes,
            _read: read,
        }
    }

    /// Close `session_id` and delete its ephemeral objects. In Raft mode one replicated
    /// `WAL_CMD_SESSION_CLOSE` covers the objects too.
    fn close_session(&self, session_id: u64) -> Result<u32, DataError> {
        self.close_session_inner(session_id, None)
    }

    /// Expire `session_id` only if it still exists and remains due (`expires_at_ms <= now_ms`)
    /// after acquiring `session_lifecycle_gate.write()`, so a concurrent heartbeat that renewed
    /// the session is never overwritten by a stale reaper tick.
    fn expire_session_if_due(&self, session_id: u64, now_ms: u64) -> Result<u32, DataError> {
        self.close_session_inner(session_id, Some(now_ms))
    }

    fn close_session_inner(
        &self,
        session_id: u64,
        expire_at_ms: Option<u64>,
    ) -> Result<u32, DataError> {
        if self.log.is_replicated() {
            let _lifecycle = self
                .session_lifecycle_gate
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let ephemeral_oids: Vec<u64> = {
                let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                let Some(session) = sessions.get(session_id) else {
                    if expire_at_ms.is_none() {
                        OBSERVED.set(true);
                    }
                    return Ok(0);
                };
                if expire_at_ms.is_some_and(|now_ms| session.expires_at_ms > now_ms) {
                    return Ok(0);
                }
                session.ephemeral_objects.iter().copied().collect()
            };
            let entries = self.catalog_entries(&ephemeral_oids);
            let _close = self.enter_session_close();
            if let Err(err) = self.log_session_close(session_id) {
                if err.outcome_unknown() {
                    for entry in &entries {
                        entry.retire_if_live(Retirement::DeleteUnconfirmed);
                    }
                }
                return Err(err);
            }
            return Ok(self.remove_session_objects(session_id).len() as u32);
        }

        // For reaper expiry (`expire_at_ms.is_some()`), hold `session_lifecycle_gate.write()`
        // across the expiry re-check and object deletions so a concurrent heartbeat cannot renew
        // the session out from under the reaper. Unconditional `close_session` keeps the loop
        // below so concurrent local closes and object creates don't hold the write gate across
        // individual object `durable_gate` waits.
        let _expiry_lifecycle = expire_at_ms.map(|_| {
            self.session_lifecycle_gate
                .write()
                .unwrap_or_else(|e| e.into_inner())
        });
        let mut reaped = 0;
        let close_error = |removed, err| {
            if removed == 0 {
                err
            } else {
                DataError::Timeout(format!(
                    "session close removed {removed} objects before failing: {err}"
                ))
            }
        };
        loop {
            let ids: Vec<_> = {
                let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                let Some(session) = sessions.get(session_id) else {
                    return Ok(reaped);
                };
                if expire_at_ms.is_some_and(|now_ms| session.expires_at_ms > now_ms) {
                    return Ok(reaped);
                }
                session.ephemeral_objects.iter().copied().collect()
            };
            if ids.is_empty() {
                let _close_lifecycle = _expiry_lifecycle.is_none().then(|| {
                    self.session_lifecycle_gate
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                });
                let is_fenced = {
                    let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(session) = sessions.get(session_id) else {
                        return Ok(reaped);
                    };
                    if expire_at_ms.is_some_and(|now_ms| session.expires_at_ms > now_ms) {
                        return Ok(reaped);
                    }
                    if !session.ephemeral_objects.is_empty() {
                        continue;
                    }
                    session.fencing.is_some()
                };
                let _close = is_fenced.then(|| self.enter_session_close());
                if is_fenced {
                    self.log_session_close(session_id)
                        .map_err(|err| close_error(reaped, err))?;
                }
                let (_, locks) = self
                    .sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .close_with_locks(session_id);
                self.release_session_locks(locks, self.clock.now_ms());
                return Ok(reaped);
            }
            for id in ids {
                if let Ok(entry) = self.lookup_object_unchecked(id) {
                    if !entry.meta.ephemeral || entry.meta.session_id != session_id {
                        self.sessions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .detach_ephemeral(session_id, id);
                        continue;
                    }
                    let removed = self
                        .delete_local_session_object(&entry)
                        .map_err(|err| close_error(reaped, err))?;
                    reaped += u32::from(removed);
                } else {
                    self.sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .detach_ephemeral(session_id, id);
                }
            }
        }
    }

    fn catalog_entries(&self, object_ids: &[u64]) -> Vec<Arc<ObjectEntry>> {
        if object_ids.is_empty() {
            return Vec::new();
        }
        let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
        object_ids
            .iter()
            .filter_map(|oid| cat.by_id.get(oid).cloned())
            .collect()
    }

    fn delete_local_session_object(&self, entry: &Arc<ObjectEntry>) -> Result<bool, DataError> {
        let logged = match self.persist_delete_if_logged(entry) {
            Err(DataError::NotFound(_))
                if matches!(
                    entry.retirement(),
                    Some(Retirement::Deleted | Retirement::Unconfirmed)
                ) =>
            {
                return Ok(false);
            }
            result => result?,
        };
        if !logged {
            UNLOGGED_EFFECT.set(true);
        }
        Ok(self.unlink_object(entry))
    }

    fn log_session_close(&self, session_id: u64) -> Result<(), DataError> {
        let mut w = BinWriter::with_capacity(16);
        w.write_u8(WAL_CMD_SESSION_CLOSE);
        w.write_u64(session_id);
        self.commit_wal_bytes(w.as_slice()).map(drop)
    }

    fn remove_session_objects(&self, session_id: u64) -> Vec<Arc<ObjectEntry>> {
        let (ephemeral_oids, held_locks) = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .close_with_locks(session_id);
        let mut removed = Vec::with_capacity(ephemeral_oids.len());
        {
            let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
            for oid in ephemeral_oids {
                if cat
                    .by_id
                    .get(&oid)
                    .is_some_and(|e| e.meta.ephemeral && e.meta.session_id == session_id)
                {
                    let entry = cat.by_id.remove(&oid).unwrap();
                    removed.push(entry);
                }
            }
        }
        for e in &removed {
            self.reaper.retire(e);
            e.retire_deleted();
            e.close_and_wake();
        }
        self.release_session_locks(held_locks, self.clock.now_ms());
        removed
    }

    fn handle_create_or_open(
        &self,
        caller: Caller<'_>,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let req = CreateOrOpenReq::decode(&mut r)?;
        r.finish()?;
        authorize(caller, &req.namespace, Opcode::CreateOrOpenObject)?;
        if let Caller::Job(grant) = caller {
            // A job opens what its grant names and creates nothing.
            if req.name.is_empty() {
                return Err(DataError::Unauthorized(format!(
                    "the grant for {} does not allow creating an object",
                    grant.grant().job_id
                )));
            }
            OBSERVED.set(true);
            return self.open_named(caller, &req.namespace, &req.name, Some(req.kind), out);
        }
        let resp = self.create_or_open_internal(req)?;
        resp.encode(out);
        Ok(())
    }

    /// Whether the entry's creation has yet to reach the log. Its id is handed to nobody until
    /// it has: a later request carries the number alone, and the number of a creation that did
    /// not commit is given to the next one.
    fn creation_pending(&self, entry: &ObjectEntry) -> bool {
        !entry.logged_in_wal_fast.load(Ordering::Acquire)
            && entry.needs_creation_record(self.log.is_replicated())
    }

    /// Waits, within one proposal timeout of the read's dispatch, for the publishers of the
    /// entries a by-name read met unlogged: a CREATE can be committed before its publisher has
    /// marked the entry. True if any is logged now.
    fn settle_pending(&self, pending: &[Arc<ObjectEntry>]) -> Result<bool, DataError> {
        let started = READ_STARTED.get().unwrap_or_else(Instant::now);
        let deadline = started + self.log.proposal_timeout();
        let mut published = false;
        for entry in pending {
            #[cfg(test)]
            let mut waiting = abandoned::ReadWaitTime::default();
            // Once the entry is marked, whoever holds its gate is a later writer of the object.
            while self.creation_pending(entry)
                && matches!(entry.durable_gate.try_lock(), Err(TryLockError::WouldBlock))
            {
                #[cfg(test)]
                waiting.contended(entry.meta.object_id);
                if Instant::now() >= deadline {
                    #[cfg(test)]
                    if let Some(hook) = abandoned::AT_READ_DEADLINE.take() {
                        hook();
                    }
                    // The publisher may have marked the entry since the loop read it.
                    if !self.creation_pending(entry) {
                        break;
                    }
                    return Err(DataError::Timeout(
                        "an object's creation is still being logged".into(),
                    ));
                }
                std::thread::sleep(Duration::from_micros(200));
            }
            published |= !self.creation_pending(entry);
        }
        Ok(published)
    }

    fn open_existing(&self, entry: &ObjectEntry) -> Result<CreateOrOpenResp, DataError> {
        if self.creation_pending(entry) {
            // The creation is its publisher's to log: wait for it at the gate.
            match self.durable_gate(entry).map(drop) {
                Ok(()) if !self.creation_pending(entry) => {}
                Err(err) if !matches!(err, DataError::NotFound(_)) || !self.log.is_replicated() => {
                    return Err(err);
                }
                _ => return Err(self.leadership_error("the object's creation is not confirmed")),
            }
        }
        let (read_token, write_token) = match &entry.body {
            PrimitiveBody::Future(f) => f.tokens(),
            _ => (0, 0),
        };
        Ok(CreateOrOpenResp {
            object_id: entry.meta.object_id,
            created: false,
            kind: entry.meta.kind,
            consistency: entry.meta.consistency,
            read_token,
            write_token,
        })
    }

    pub fn create_or_open_internal(
        &self,
        req: CreateOrOpenReq,
    ) -> Result<CreateOrOpenResp, DataError> {
        self.create_or_open_entry(req).map(|(_, resp)| resp)
    }

    /// Also answers the entry the request resolved: by the time a caller looks its number up
    /// again, a recovery can have given the number to another object.
    fn create_or_open_entry(
        &self,
        mut req: CreateOrOpenReq,
    ) -> Result<(Arc<ObjectEntry>, CreateOrOpenResp), DataError> {
        // A caller outside dispatch has no final barrier behind it.
        let unconfirmed = ADMITTED_TERM.get() == 0 && self.log.is_replicated();
        let term = if unconfirmed {
            self.log.check_leader()?;
            self.ensure_leader_synced()?
        } else {
            ADMITTED_TERM.get()
        };
        let _admitted = AdmittedTerm::enter(term);
        let now_ms = self.clock.now_ms();
        if let (Some(lo), Some(hi)) = (req.min_val, req.max_val)
            && lo > hi
        {
            return Err(DataError::InvalidArgument(format!(
                "min_val ({lo}) cannot exceed max_val ({hi})"
            )));
        }
        if req.kind == ObjectKind::Counter
            && req.consistency == Consistency::Regional
            && (req.min_val.is_some() || req.max_val.is_some())
        {
            return Err(DataError::InvalidArgument(
                "bounded counters (min_val / max_val) require Consistency::Global".into(),
            ));
        }

        let ephemeral = req.name.is_empty();
        if ephemeral && is_reserved_namespace(&req.namespace) {
            return Err(DataError::InvalidArgument(
                "ephemeral objects are not permitted in reserved namespaces".into(),
            ));
        }
        if req.home_region.is_empty() {
            req.home_region = self.cfg.region_name.clone();
        }

        let confirm_observation = |home_answered| -> Result<(), DataError> {
            if unconfirmed {
                self.confirm_local_answer(term, &Ok(()), home_answered)?;
            } else {
                OBSERVED.set(true);
            }
            Ok(())
        };
        let open_existing = |entry: &Arc<ObjectEntry>, home_answered| {
            let resp = self.open_existing(entry).map_err(|err| {
                if home_answered {
                    DataError::Timeout(format!(
                        "home answered CREATE before the local open failed: {err}"
                    ))
                } else {
                    err
                }
            })?;
            confirm_observation(home_answered)?;
            if entry.meta.kind != req.kind {
                let err = DataError::KindMismatch(format!(
                    "object '{}/{}' already exists with kind {:?}, requested {:?}",
                    req.namespace, req.name, entry.meta.kind, req.kind
                ));
                return Err(if home_answered {
                    DataError::Timeout(format!(
                        "home answered CREATE before the local open failed: {err}"
                    ))
                } else {
                    err
                });
            }
            Ok((Arc::clone(entry), resp))
        };

        // Fast check for existing named object.
        if !ephemeral {
            let existing = {
                let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
                cat.get_by_name(&req.namespace, &req.name)
                    .and_then(|id| cat.by_id.get(&id).cloned())
            };
            if let Some(entry) = existing {
                return open_existing(&entry, false);
            }
        }

        // If this is a Global object homed in a remote region, forward CreateOrOpen to home first!
        let is_remote_global =
            req.consistency == Consistency::Global && req.home_region != self.cfg.region_name;
        let (remote_object_id, remote_tokens) = if is_remote_global {
            Self::check_region_forward(&req.home_region)?;
            if !self.remote_regions.has_region(&req.home_region) {
                return Err(DataError::InvalidArgument(format!(
                    "home_region '{}' is not configured on region '{}'",
                    req.home_region, self.cfg.region_name
                )));
            }
            if ephemeral && req.session_id != 0 {
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .validate_active_session(req.session_id, now_ms)?;
            }
            let mut fw = BinWriter::with_capacity(128);
            req.encode(&mut fw);
            let (_hdr, resp_bytes) = self.remote_regions.forward_raw(
                &req.home_region,
                Opcode::CreateOrOpenObject,
                0,
                fw.as_slice(),
            )?;
            UNLOGGED_EFFECT.set(true);
            let mut rr = BinReader::new(&resp_bytes);
            let remote_resp = CreateOrOpenResp::decode(&mut rr).map_err(|err| {
                DataError::Timeout(format!(
                    "home answered CREATE with malformed response: {err}"
                ))
            })?;
            rr.finish().map_err(|err| {
                DataError::Timeout(format!(
                    "home answered CREATE with malformed response: {err}"
                ))
            })?;
            (
                Some(remote_resp.object_id),
                Some((remote_resp.read_token, remote_resp.write_token)),
            )
        } else {
            (None, None)
        };

        // Generate capability tokens for Futures (distinct non-zero 128-bit values).
        let (read_token, write_token) = if let Some(toks) = remote_tokens {
            toks
        } else if req.kind == ObjectKind::Future {
            let rt = generate_capability_token();
            let mut wt = generate_capability_token();
            while wt == rt {
                wt = generate_capability_token();
            }
            (rt, wt)
        } else {
            (0, 0)
        };

        let body = build_primitive_body(&req, self.cfg.region_id, read_token, write_token)
            .map_err(|err| {
                if is_remote_global {
                    DataError::Timeout(format!(
                        "home answered CREATE before local object construction failed: {err}"
                    ))
                } else {
                    err
                }
            })?;

        // Serialize session-bound ephemeral creation against concurrent session close, expiry,
        // and fenced-session supersession from attachment through WAL_CMD_CREATE_OBJECT commit.
        let _session_gate = (ephemeral && req.session_id != 0).then(|| {
            self.session_lifecycle_gate
                .read()
                .unwrap_or_else(|e| e.into_inner())
        });

        // Insert into catalog under write lock (re-checking named race).
        let (entry, created) = {
            let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
            if !ephemeral
                && let Some(existing_id) = cat.get_by_name(&req.namespace, &req.name)
                && let Some(existing) = cat.by_id.get(&existing_id).cloned()
            {
                drop(cat);
                return open_existing(&existing, is_remote_global);
            }

            // Publication must precede the settler's catalog walk or follow the replacement.
            if term != 0 && self.synced_leader_term.load(Ordering::Acquire) != term {
                let msg = "catalog changed while creating the object";
                return Err(if is_remote_global {
                    DataError::Timeout(msg.into())
                } else {
                    self.leadership_error(msg)
                });
            }
            let (object_id, next_local_object_id) = if is_remote_global {
                let id = self
                    .next_remote_alias_id
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                        cur.checked_add(1)
                    })
                    .map_err(|_| {
                        DataError::Timeout(
                            "home answered CREATE before local alias allocation failed: remote alias object ID space exhausted"
                                .into(),
                        )
                    })?;
                (id, None)
            } else {
                let id = cat.next_object_id;
                if id >= REMOTE_ALIAS_ID_BASE {
                    return Err(DataError::InvalidArgument(
                        "object ID space exhausted".into(),
                    ));
                }
                let Some(next_id) = id.checked_add(1) else {
                    return Err(DataError::InvalidArgument(
                        "object ID space exhausted".into(),
                    ));
                };
                (id, Some(next_id))
            };
            if ephemeral && req.session_id != 0 {
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .attach_ephemeral(req.session_id, object_id, now_ms)
                    .map_err(|err| {
                        if is_remote_global {
                            DataError::Timeout(format!(
                                "home answered CREATE before the local attachment failed: {err}"
                            ))
                        } else {
                            err
                        }
                    })?;
            }
            if let Some(next_object_id) = next_local_object_id {
                cat.next_object_id = next_object_id;
            }

            let standalone_expires_at_ms = if ephemeral && req.session_id == 0 {
                let ttl = if req.ttl_ms == 0 {
                    DEFAULT_EPHEMERAL_TTL_MS
                } else {
                    req.ttl_ms
                };
                Some(now_ms.saturating_add(ttl))
            } else {
                None
            };

            let durable_default = req.durable_default || req.kind.always_durable();
            if durable_default {
                self.any_durable_default.store(true, Ordering::Relaxed);
            }
            let meta = ObjectMeta {
                object_id,
                kind: req.kind,
                reserved_namespace: is_reserved_namespace(&req.namespace),
                namespace: req.namespace.clone(),
                name: req.name.clone(),
                ephemeral,
                session_id: if ephemeral { req.session_id } else { 0 },
                standalone_expires_at_ms,
                consistency: req.consistency,
                durable_default,
                home_region: req.home_region.clone(),
                remote_object_id,
            };

            let entry =
                ObjectEntry::registered(&self.apply_queues, meta, req.clone(), false, term, body);
            cat.by_id.insert(object_id, Arc::clone(&entry));
            if !ephemeral {
                cat.insert_by_name(&req.namespace, req.name.clone(), object_id);
            }
            self.reaper.register_standalone(&entry);
            (entry, true)
        };

        #[cfg(test)]
        if let Some(after_insert) = abandoned::AFTER_CATALOG_INSERT.take() {
            after_insert();
        }

        // Persist named or always-durable objects to WAL + quorum immediately; roll back catalog
        // insertion if WAL/quorum persistence fails!
        if created
            && entry.needs_creation_record(self.log.is_replicated())
            && let Err(err) = self
                .durable_gate(&entry)
                .and_then(|_gate| self.ensure_object_logged(&entry))
        {
            #[cfg(test)]
            if let Some(before_rollback) = abandoned::BEFORE_CREATE_ROLLBACK.take() {
                before_rollback();
            }
            let err = {
                let _gate = entry.durable_gate.lock().unwrap_or_else(|e| e.into_inner());
                let logged = *entry
                    .wal_create_mu
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let err = if (logged
                    || entry.create_append_timed_out.load(Ordering::Acquire)
                    || is_remote_global)
                    && !matches!(err, DataError::Timeout(_))
                {
                    let reason = if is_remote_global {
                        "home answered CREATE before local logging failed"
                    } else {
                        "object creation may already be logged"
                    };
                    DataError::Timeout(format!("{reason}: {err}"))
                } else {
                    err
                };
                if logged {
                    return Err(err);
                }
                entry.retire_if_live(if entry.create_append_timed_out.load(Ordering::Acquire) {
                    Retirement::Unconfirmed
                } else {
                    Retirement::Deleted
                });
                err
            };
            let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = cat.by_id.get(&entry.meta.object_id)
                && Arc::ptr_eq(existing, &entry)
            {
                cat.by_id.remove(&entry.meta.object_id);
                if !entry.meta.ephemeral
                    && cat.get_by_name(&entry.meta.namespace, &entry.meta.name)
                        == Some(entry.meta.object_id)
                {
                    cat.remove_by_name(&entry.meta.namespace, &entry.meta.name);
                }
                if entry.meta.ephemeral && entry.meta.session_id != 0 {
                    self.sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .detach_ephemeral(entry.meta.session_id, entry.meta.object_id);
                }
                self.reaper.retire(&entry);
            }
            entry.close_and_wake();
            return Err(err);
        }

        if is_remote_global {
            confirm_observation(true)?;
        }
        let resp = CreateOrOpenResp {
            object_id: entry.meta.object_id,
            created,
            kind: entry.meta.kind,
            consistency: entry.meta.consistency,
            read_token,
            write_token,
        };
        Ok((entry, resp))
    }

    fn handle_delete_object(
        &self,
        caller: Caller<'_>,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        r.finish()?;

        let entry = match self.lookup_object(caller, object_id, Opcode::DeleteObject) {
            Err(DataError::NotFound(_)) => {
                OBSERVED.set(true);
                out.write_u8(0);
                return Ok(());
            }
            found => found?,
        };

        // Forward Global deletes to home_region FIRST and propagate errors (except NotFound)
        // BEFORE removing locally!
        let ordered = if entry.is_remote_global(&self.cfg.region_name) {
            match self.forward_object_op(&entry, Opcode::DeleteObject, 0, payload) {
                Ok(_) | Err(DataError::NotFound(_)) => {}
                Err(err) => return Err(err),
            }
            true
        } else {
            self.persist_delete_if_logged(&entry)?
        };

        let check = if ordered {
            MutationCheck::default()
        } else {
            self.mutation_check(caller)
        };
        let removed = self.unlink_object_checked(check, &entry)?;
        if !ordered {
            UNLOGGED_EFFECT.set(true);
        }
        out.write_u8(u8::from(removed));
        Ok(())
    }

    fn unlink_object(&self, entry: &Arc<ObjectEntry>) -> bool {
        self.unlink_object_checked(MutationCheck::default(), entry)
            .expect("unrestricted mutation")
    }

    fn unlink_object_checked(
        &self,
        check: MutationCheck<'_>,
        entry: &Arc<ObjectEntry>,
    ) -> Result<bool, DataError> {
        let object_id = entry.meta.object_id;
        let removed = {
            let mut cat =
                check.locked(|| self.catalog.write().unwrap_or_else(|e| e.into_inner()))?;
            entry.retire_deleted();
            if let Some(cur) = cat.by_id.get(&object_id)
                && Arc::ptr_eq(cur, entry)
            {
                let e = cat.by_id.remove(&object_id).unwrap();
                if !e.meta.ephemeral {
                    cat.remove_by_name(&e.meta.namespace, &e.meta.name);
                } else if e.meta.session_id != 0 {
                    self.sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .detach_ephemeral(e.meta.session_id, object_id);
                }
                Some(e)
            } else {
                None
            }
        };

        if let Some(e) = removed {
            self.reaper.retire(&e);
            e.close_and_wake();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn handle_blob_roots(&self, payload: &[u8], out: &mut BinWriter) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let after = r.read_blob_id()?;
        let limit = match r.read_u32()? as usize {
            0 => MAX_BLOB_ROOTS_PAGE,
            n => n.min(MAX_BLOB_ROOTS_PAGE),
        };
        r.finish()?;
        let (ids, done) = self.blob_roots_page(after, limit);
        out.write_u8(u8::from(done));
        out.write_u32(ids.len() as u32);
        for id in &ids {
            out.write_raw(&id.to_bytes());
        }
        Ok(())
    }

    fn handle_list_objects(
        &self,
        caller: Caller<'_>,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let namespace = r.read_str_slice()?;
        let kind_filter = r.read_u8()?;
        r.finish()?;

        if !namespace.is_empty() {
            authorize(caller, namespace, Opcode::ListObjects)?;
        }

        let filter_kind = if kind_filter == 0 {
            None
        } else {
            Some(ObjectKind::from_u8(kind_filter).ok_or_else(|| {
                DataError::InvalidArgument(format!("invalid kind_filter {kind_filter}"))
            })?)
        };

        let allow_reserved = can_read_reserved(caller);
        let mut settled = false;
        let mut items: Vec<ObjectMeta> = loop {
            let mut pending = Vec::new();
            let items = {
                let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
                cat.by_id
                    .values()
                    .filter(|e| {
                        (allow_reserved || !e.meta.reserved_namespace)
                            && (namespace.is_empty() || e.meta.namespace == namespace)
                            && filter_kind.is_none_or(|k| e.meta.kind == k)
                    })
                    .filter(|e| {
                        let unlogged = self.creation_pending(e);
                        if unlogged && !settled {
                            pending.push(Arc::clone(e));
                        }
                        !unlogged
                    })
                    .map(|e| e.meta.clone())
                    .collect()
            };
            if settled || !self.settle_pending(&pending)? {
                break items;
            }
            settled = true;
        };
        items.sort_unstable_by_key(|m| m.object_id);

        let max_frame = MAX_DATA_FRAME_LEN as usize;
        let count_pos = out.len();
        out.write_u32(0);
        let mut wire_bytes = 4usize;
        let mut written = 0u32;
        for m in items {
            let item_wire = 19usize
                .saturating_add(m.namespace.len())
                .saturating_add(m.name.len());
            if wire_bytes.saturating_add(item_wire) > max_frame {
                break;
            }
            wire_bytes += item_wire;
            out.write_u64(m.object_id);
            out.write_u8(m.kind as u8);
            out.write_u8(u8::from(m.ephemeral));
            out.write_u8(m.consistency as u8);
            out.write_str(&m.namespace);
            out.write_str(&m.name);
            written += 1;
        }
        out.patch_u32(count_pos, written);
        Ok(())
    }

    fn handle_open_object(
        &self,
        caller: Caller<'_>,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let namespace = r.read_str_slice()?;
        let name = r.read_str_slice()?;
        let kind_raw = r.read_u8()?;
        r.finish()?;

        authorize(caller, namespace, Opcode::OpenObject)?;

        if name.is_empty() {
            return Err(DataError::InvalidArgument(
                "object name must not be empty".into(),
            ));
        }
        let expected_kind = if kind_raw == 0 {
            None
        } else {
            Some(ObjectKind::from_u8(kind_raw).ok_or_else(|| {
                DataError::InvalidArgument(format!("unknown object kind {kind_raw}"))
            })?)
        };
        self.open_named(caller, namespace, name, expected_kind, out)
    }

    /// Answer the id of the object named `namespace/name`, never creating it. Under a job's
    /// grant an object the grant does not name answers as one that does not exist.
    fn open_named(
        &self,
        caller: Caller<'_>,
        namespace: &str,
        name: &str,
        expected_kind: Option<ObjectKind>,
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        if let Caller::Job(grant) = caller {
            self.check_expiry(grant.grant().job_id, grant.grant().not_after_unix_ms)?;
        }
        let not_found = || DataError::NotFound(format!("object '{namespace}/{name}' not found"));
        let pending = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.get_by_name(namespace, name)
                .and_then(|object_id| cat.by_id.get(&object_id))
                .filter(|e| self.creation_pending(e))
                .filter(|e| match caller {
                    Caller::Job(grant) => {
                        grant.names_object(e.meta.object_id, e.meta.kind, &e.meta.namespace)
                    }
                    _ => true,
                })
                .cloned()
        };
        if let Some(entry) = pending {
            // A publisher that holds the gate may already have committed the CREATE.
            self.settle_pending(std::slice::from_ref(&entry))?;
            #[cfg(test)]
            if let Some(hook) = abandoned::AFTER_OPEN_SETTLED.take() {
                hook();
            }
        }
        let entry = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            let entry = cat
                .get_by_name(namespace, name)
                .and_then(|object_id| cat.by_id.get(&object_id))
                .filter(|e| !self.creation_pending(e))
                .ok_or_else(not_found)?;
            if let Caller::Job(grant) = caller
                && !grant.names_object(entry.meta.object_id, entry.meta.kind, &entry.meta.namespace)
            {
                return Err(not_found());
            }
            Arc::clone(entry)
        };
        if let Caller::Job(grant) = caller {
            let raised_at = grant.raised_at();
            if entry.settled_through.load(Ordering::Acquire) < raised_at {
                match self.settle_before(&entry, raised_at) {
                    Ok(()) => self.recheck_grant(caller)?,
                    Err(DataError::NotFound(_)) => return Err(not_found()),
                    Err(err) => return Err(err),
                }
            }
        }
        if let Some(expected) = expected_kind
            && entry.meta.kind != expected
        {
            return Err(DataError::KindMismatch(format!(
                "object '{namespace}/{name}' has kind {:?}, requested {expected:?}",
                entry.meta.kind
            )));
        }
        let (read_token, write_token) = match &entry.body {
            PrimitiveBody::Future(f) => {
                let (read_token, write_token) = f.tokens();
                let may_write = authorize_reserved_write(
                    caller,
                    entry.meta.reserved_namespace,
                    Opcode::OpenObject,
                )
                .is_ok()
                    && match caller {
                        Caller::Job(grant) => grant
                            .check_object(
                                Opcode::FutureResolve,
                                entry.meta.object_id,
                                entry.meta.kind,
                                &entry.meta.namespace,
                                self.clock.now_ms(),
                            )
                            .is_ok(),
                        _ => true,
                    };
                (read_token, if may_write { write_token } else { 0 })
            }
            _ => (0, 0),
        };
        CreateOrOpenResp {
            object_id: entry.meta.object_id,
            created: false,
            kind: entry.meta.kind,
            consistency: entry.meta.consistency,
            read_token,
            write_token,
        }
        .encode(out);
        Ok(())
    }

    fn handle_object_scan(
        &self,
        caller: Caller<'_>,
        stale_ok: bool,
        follower_read: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let namespace = r.read_str_slice()?;
        let kind_filter = r.read_u8()?;
        let name_prefix = r.read_str_slice()?;
        let after_name = r.read_opt_str_slice()?;
        let limit_raw = r.read_u32()?;
        r.finish()?;

        if namespace.is_empty() {
            return Err(DataError::InvalidArgument(
                "namespace must not be empty".into(),
            ));
        }
        authorize(caller, namespace, Opcode::ObjectScan)?;

        let filter_kind = if kind_filter == 0 {
            None
        } else {
            Some(ObjectKind::from_u8(kind_filter).ok_or_else(|| {
                DataError::InvalidArgument(format!("invalid kind_filter {kind_filter}"))
            })?)
        };
        let limit = if limit_raw == 0 {
            MAX_OBJECT_SCAN_LIMIT as usize
        } else {
            (limit_raw as usize).min(MAX_OBJECT_SCAN_LIMIT as usize)
        };
        let max_frame = MAX_DATA_FRAME_LEN as usize;

        let mut resume_after = None;
        let mut cursor = None;
        let mut selected = Vec::new();
        let mut pending = Vec::new();
        let mut settled = false;
        let done = loop {
            #[cfg(test)]
            if resume_after.is_some() && tests::CHECK_SCAN_HOLDS.get() {
                assert!(
                    self.catalog.try_write().is_ok(),
                    "catalog still locked between batches"
                );
            }
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            let Some(ns_map) = cat.by_name.get(namespace) else {
                break true;
            };

            let start_bound: Bound<&str> = match resume_after.as_deref().or(after_name) {
                Some(after) if after >= name_prefix => Bound::Excluded(after),
                _ => Bound::Included(name_prefix),
            };

            selected.reserve(limit.min(ns_map.len()));
            let mut wire_rows_bytes = 0usize;
            let mut last_examined = cursor.as_deref();
            let mut done = true;

            let mut batch_end = None;
            let names = ns_map.range::<str, _>((start_bound, Bound::Unbounded));
            for (i, (name, &object_id)) in names.take(MAX_OBJECT_SCAN_EXAMINED).enumerate() {
                #[cfg(test)]
                assert!(
                    !tests::CHECK_SCAN_HOLDS.get() || i < MAX_OBJECT_SCAN_EXAMINED,
                    "{} names visited in one hold",
                    i + 1
                );
                if !name.starts_with(name_prefix) {
                    break;
                }
                if i + 1 == MAX_OBJECT_SCAN_EXAMINED {
                    batch_end = Some((name, object_id));
                }
                let Some(entry) = cat.by_id.get(&object_id) else {
                    continue;
                };
                if self.creation_pending(entry) {
                    if !settled {
                        pending.push(Arc::clone(entry));
                    }
                    continue;
                }
                if selected.len() >= limit {
                    done = false;
                    break;
                }
                let matches_kind = filter_kind.is_none_or(|k| entry.meta.kind == k);
                let next_rows_bytes = if matches_kind {
                    wire_rows_bytes.saturating_add(22usize.saturating_add(name.len()))
                } else {
                    wire_rows_bytes
                };
                let total_wire = 9usize
                    .saturating_add(name.len())
                    .saturating_add(next_rows_bytes);
                if total_wire > max_frame {
                    if last_examined.is_none() {
                        return Err(DataError::InvalidFrame(format!(
                            "object name ({} bytes) exceeds max frame size",
                            name.len()
                        )));
                    }
                    done = false;
                    break;
                }

                last_examined = Some(name.as_str());
                if matches_kind {
                    wire_rows_bytes = next_rows_bytes;
                    selected.push(Arc::clone(entry));
                }
            }

            cursor = last_examined.map(str::to_owned);
            if done && let Some((name, last_object_id)) = batch_end {
                if cursor.is_none() {
                    resume_after = Some(name.clone());
                    continue;
                }
                // Check the range endpoint without walking or testing another name.
                let end = name_prefix.char_indices().rev().find_map(|(pos, ch)| {
                    let next = (ch..=char::MAX).nth(1)?;
                    let mut end = name_prefix[..pos].to_owned();
                    end.push(next);
                    Some(end)
                });
                let upper = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
                done = ns_map
                    .range::<str, _>((Bound::Unbounded, upper))
                    .next_back()
                    .is_some_and(|(_, &last_id)| last_id == last_object_id);
            }
            drop(cat);
            if settled || !self.settle_pending(&pending)? {
                break done;
            }
            // A name met unlogged is published now: read the page again, once.
            settled = true;
            pending.clear();
            resume_after = None;
            cursor = None;
            selected.clear();
        };

        let mut now_ms: Option<u64> = None;
        out.write_u8(u8::from(done));
        out.write_str(cursor.as_deref().unwrap_or(""));
        out.write_u32(selected.len() as u32);
        for entry in &selected {
            self.wait_replicated_read_applies(entry, stale_ok)?;
            let count = match &entry.body {
                PrimitiveBody::Dict(d) => d.len(),
                PrimitiveBody::Queue(q) => {
                    let eval_clock = (!follower_read)
                        .then(|| *now_ms.get_or_insert_with(|| self.clock.now_ms()));
                    q.live_count_readonly(eval_clock)
                }
                PrimitiveBody::Ring(r) => r.stats().len,
                PrimitiveBody::Counter(_) | PrimitiveBody::Lock(_) | PrimitiveBody::Future(_) => 0,
            };
            out.write_u64(entry.meta.object_id);
            out.write_u8(entry.meta.kind as u8);
            out.write_u8(entry.meta.consistency as u8);
            out.write_str(&entry.meta.name);
            out.write_u64(count);
        }
        Ok(())
    }

    fn handle_cancel_stream(
        &self,
        conn_id: u64,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let target_stream_id = r.read_u64()?;
        r.finish()?;
        let cancelled = self.cancel_stream_for_conn(conn_id, target_stream_id);
        out.write_u8(u8::from(cancelled));
        Ok(())
    }

    /// Store batch spans with single-item size validation, zero-copy `SharedSlice` on the hot
    /// path, and owned inline copies when large sibling payloads spill to `rvisor-blob` (so
    /// small items never pin an oversized request buffer in memory).
    fn store_batch_spans(
        &self,
        payload: Vec<u8>,
        spans: &[(u32, u32)],
    ) -> (Result<Vec<StoredValue>, DataError>, Vec<u8>) {
        let (res, recycled, _wire) = self.store_batch_spans_with_wire(payload, spans);
        (res, recycled)
    }

    fn store_batch_spans_with_wire(
        &self,
        payload: Vec<u8>,
        spans: &[(u32, u32)],
    ) -> StoredBatchWithWire {
        let mut any_spilled = false;
        let mut inline_bytes = 0usize;
        for &(_, len) in spans {
            let len_usize = len as usize;
            if len_usize > MAX_SINGLE_ITEM_PAYLOAD_LEN {
                return (
                    Err(DataError::InvalidArgument(format!(
                        "item payload length {len_usize} exceeds max {MAX_SINGLE_ITEM_PAYLOAD_LEN}"
                    ))),
                    payload,
                    None,
                );
            }
            if len_usize > self.spiller.threshold() {
                any_spilled = true;
            } else {
                inline_bytes = inline_bytes.saturating_add(len_usize);
            }
        }

        let avoid_pinning =
            any_spilled && payload.len() > inline_bytes.saturating_mul(2).saturating_add(4096);
        if avoid_pinning {
            let mut stored = Vec::with_capacity(spans.len());
            for &(start, len) in spans {
                let s = start as usize;
                let e = s + (len as usize);
                match self.spiller.store_slice(&payload[s..e]) {
                    Ok(sv) => stored.push(sv),
                    Err(err) => return (Err(err), payload, None),
                }
            }
            return (Ok(stored), payload, None);
        }

        let shared_buf = Arc::new(payload);
        let mut stored = Vec::with_capacity(spans.len());
        for &(start, len) in spans {
            match self.spiller.store_shared(&shared_buf, start, len) {
                Ok(sv) => stored.push(sv),
                Err(err) => {
                    let recycled = Arc::try_unwrap(shared_buf).unwrap_or_default();
                    return (Err(err), recycled, None);
                }
            }
        }
        let inline_wire = if !any_spilled { Some(shared_buf) } else { None };
        (Ok(stored), Vec::new(), inline_wire)
    }

    // -----------------------------------------------------------------------
    // Ring (0x01xx)
    // -----------------------------------------------------------------------

    fn handle_ring_append_owned(
        &self,
        caller: Caller<'_>,
        flags: u16,
        durable_flag: bool,
        payload: Vec<u8>,
        out: &mut BinWriter,
    ) -> (Result<(), DataError>, Vec<u8>) {
        let parsed = (|| -> Result<(u64, Vec<(u32, u32)>), DataError> {
            let mut r = BinReader::new(&payload);
            let oid = r.read_u64()?;
            let count = r.read_checked_count(4)?;
            let mut spans = Vec::with_capacity(count);
            for _ in 0..count {
                spans.push(r.read_bytes_span()?);
            }
            r.finish()?;
            Ok((oid, spans))
        })();
        let (object_id, spans) = match parsed {
            Ok(p) => p,
            Err(err) => return (Err(err), payload),
        };

        let entry = match self.lookup_object_kind(
            caller,
            object_id,
            ObjectKind::Ring,
            Opcode::RingAppend,
        ) {
            Ok(e) => e,
            Err(err) => return (Err(err), payload),
        };
        if entry.is_remote_global(&self.cfg.region_name) {
            let res = self
                .forward_object_op(&entry, Opcode::RingAppend, flags, &payload)
                .map(|resp| out.write_raw(&resp));
            return (res, payload);
        }

        let (stored_res, recycled, inline_wire) = self.store_batch_spans_with_wire(payload, &spans);
        let stored = match stored_res {
            Ok(s) => s,
            Err(err) => return (Err(err), recycled),
        };

        let durable = durable_flag || entry.meta.durable_default;
        let resp = if durable && !stored.is_empty() {
            let entry_clone = Arc::clone(&entry);
            let commit_res = if let Some(raw_wire) = inline_wire {
                // Zero-copy fast path: raw wire payload is ALREADY `[object_id][count][bytes...]`.
                // Prefixing `WAL_CMD_RING_APPEND_INLINE` avoids allocating & copying multi-MiB
                // WAL buffers!
                self.commit_ordered_durable_prefixed(
                    &entry,
                    &[WAL_CMD_RING_APPEND_INLINE],
                    &raw_wire,
                    move || {
                        let PrimitiveBody::Ring(ref ring) = entry_clone.body else {
                            unreachable!();
                        };
                        ring.append_batch(stored)
                    },
                )
            } else {
                let inline = self.inline_wal_values();
                let est_bytes: usize = stored
                    .iter()
                    .map(|v| {
                        if !inline && v.is_spilled() {
                            38
                        } else {
                            5 + v.byte_len()
                        }
                    })
                    .sum();
                let mut w = BinWriter::with_capacity(16 + est_bytes);
                w.write_u8(WAL_CMD_RING_APPEND);
                w.write_u64(object_id);
                w.write_u32(stored.len() as u32);
                for v in &stored {
                    if let Err(err) = self.spiller.encode_wal_value(v, inline, &mut w) {
                        return (Err(err), recycled);
                    }
                }
                self.commit_ordered_durable(&entry, w.as_slice(), move || {
                    let PrimitiveBody::Ring(ref ring) = entry_clone.body else {
                        unreachable!();
                    };
                    ring.append_batch(stored)
                })
            };
            match commit_res {
                Ok(r) => r,
                Err(err) => return (Err(err), recycled),
            }
        } else {
            if let Err(err) = self.wait_replicated_read_applies(&entry, false) {
                return (Err(err), recycled);
            }
            let PrimitiveBody::Ring(ref ring) = entry.body else {
                unreachable!();
            };
            let is_empty = stored.is_empty();
            let resp = match ring.append_batch_checked(self.mutation_check(caller), stored) {
                Ok(resp) => resp,
                Err(err) => return (Err(err), recycled),
            };
            OBSERVED.set(is_empty);
            resp
        };

        out.write_u64(resp.first_seq);
        out.write_u64(resp.last_seq);
        out.write_u64(resp.tail_seq);
        (Ok(()), recycled)
    }

    fn handle_ring_fetch(
        &self,
        conn_id: u64,
        caller: Caller<'_>,
        flags: u16,
        stream_id: u64,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let reader_id = r.read_str_slice()?;
        let from_seq = r.read_u64()?;
        let max_items = r.read_u32()?;
        let max_bytes = r.read_u32()?;
        let wait_ms = r.read_u32()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Ring, Opcode::RingFetch)?;
        if !reader_id.is_empty() {
            authorize_reserved_write(caller, entry.meta.reserved_namespace, Opcode::RingFetch)?;
        }
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::RingFetch, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let guard = if wait_ms > 0 {
            self.register_stream_cancel(conn_id, stream_id)
        } else {
            None
        };
        let cancel_ref = guard.as_ref().map(|g| g.flag.as_ref());

        self.wait_replicated_read_applies(&entry, (flags & FLAG_STALE_OK) != 0)?;
        let PrimitiveBody::Ring(ref ring) = entry.body else {
            unreachable!();
        };
        let stored_cursor = ring.fetch_into_writer_with_cursor_checked(
            self.mutation_check(caller),
            reader_id,
            from_seq,
            max_items,
            max_bytes,
            wait_ms,
            &self.spiller,
            &self.shutdown,
            cancel_ref,
            out,
        )?;
        UNLOGGED_EFFECT.set(stored_cursor);
        Ok(())
    }

    fn handle_ring_seek(
        &self,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let reader_id = r.read_str_slice()?;
        let target_seq = r.read_u64()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Ring, Opcode::RingSeek)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::RingSeek, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        self.wait_replicated_read_applies(&entry, (flags & FLAG_STALE_OK) != 0)?;
        let PrimitiveBody::Ring(ref ring) = entry.body else {
            unreachable!();
        };
        let resp = ring.seek_checked(self.mutation_check(caller), reader_id, target_seq)?;
        UNLOGGED_EFFECT.set(!reader_id.is_empty());
        out.write_u64(resp.new_cursor);
        out.write_u64(resp.earliest_seq);
        out.write_u64(resp.tail_seq);
        Ok(())
    }

    fn handle_ring_stats(
        &self,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Ring, Opcode::RingStats)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::RingStats, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        self.wait_replicated_read_applies(&entry, (flags & FLAG_STALE_OK) != 0)?;
        let PrimitiveBody::Ring(ref ring) = entry.body else {
            unreachable!();
        };
        let resp = ring.stats();
        out.write_u64(resp.earliest_seq);
        out.write_u64(resp.tail_seq);
        out.write_u64(resp.len);
        out.write_u64(resp.total_bytes);
        out.write_u64(resp.capacity);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Queue (0x02xx)
    // -----------------------------------------------------------------------

    fn handle_queue_put_owned(
        &self,
        caller: Caller<'_>,
        flags: u16,
        durable_flag: bool,
        payload: Vec<u8>,
        out: &mut BinWriter,
    ) -> (Result<(), DataError>, Vec<u8>) {
        let ParsedQueuePut {
            object_id,
            max_wait_ms,
            spans,
        } = match parse_queue_put_payload(&payload) {
            Ok(p) => p,
            Err(err) => return (Err(err), payload),
        };

        let entry =
            match self.lookup_object_kind(caller, object_id, ObjectKind::Queue, Opcode::QueuePut) {
                Ok(e) => e,
                Err(err) => return (Err(err), payload),
            };
        if entry.is_remote_global(&self.cfg.region_name) {
            let res = self
                .forward_object_op(&entry, Opcode::QueuePut, flags, &payload)
                .map(|resp| out.write_raw(&resp));
            return (res, payload);
        }

        let (stored_res, recycled) = self.store_batch_spans(payload, &spans);
        let stored = match stored_res {
            Ok(s) => s,
            Err(err) => return (Err(err), recycled),
        };

        let PrimitiveBody::Queue(ref queue) = entry.body else {
            unreachable!();
        };
        let durable = durable_flag || entry.meta.durable_default;
        let resp = if durable && !stored.is_empty() {
            let enqueued = {
                let gate = match self.durable_gate(&entry) {
                    Ok(gate) => gate,
                    Err(err) => return (Err(err), recycled),
                };
                if let Err(err) = self.ensure_object_logged(&entry) {
                    return (Err(err), recycled);
                }
                let (first_seq, expire_at_ms) = match queue.try_reserve_put(
                    stored.len() as u64,
                    max_wait_ms,
                    self.clock.now_ms(),
                ) {
                    Ok(v) => v,
                    Err(err) => return (Err(err), recycled),
                };
                let inline = self.inline_wal_values();
                let est_bytes: usize = stored
                    .iter()
                    .map(|v| {
                        if !inline && v.is_spilled() {
                            38
                        } else {
                            5 + v.byte_len()
                        }
                    })
                    .sum();
                let mut w = BinWriter::with_capacity(32 + est_bytes);
                w.write_u8(WAL_CMD_QUEUE_PUT_V2);
                w.write_u64(object_id);
                w.write_u64(first_seq);
                w.write_u64(expire_at_ms);
                w.write_u32(stored.len() as u32);
                for v in &stored {
                    if let Err(err) = self.spiller.encode_wal_value(v, inline, &mut w) {
                        return (Err(err), recycled);
                    }
                }
                let expire_seqs = queue.try_claim_pending_expired_seqs(
                    piggyback_expiry_limit(w.as_slice().len()),
                    &[],
                );
                let expire_guard = (!expire_seqs.is_empty())
                    .then(|| OwnedExpireFlushGuard::new(Arc::clone(&entry), expire_seqs.clone()));
                let entry_clone = Arc::clone(&entry);
                let clock = Arc::clone(&self.clock);
                let reaper = Arc::clone(&self.reaper);
                let apply_fn = move || {
                    if let Some(eg) = expire_guard {
                        eg.commit();
                    }
                    let PrimitiveBody::Queue(ref q) = entry_clone.body else {
                        unreachable!();
                    };
                    let resp = q.commit_put_batch(first_seq, expire_at_ms, stored, clock.as_ref());
                    if expire_at_ms > 0 {
                        reaper.register_leader(&entry_clone);
                    }
                    resp
                };
                let record = queue_wal_with_expiry(w.into_vec(), &expire_seqs);
                match self.enqueue_pipelined_under_gate(
                    &entry,
                    gate,
                    PipelinedWalPayload {
                        prefix: &[],
                        payload: &record,
                    },
                    apply_fn,
                ) {
                    Ok(enq) => enq,
                    Err(err) => return (Err(err), recycled),
                }
            };
            match self.finish_pipelined_commit(&entry, enqueued) {
                Ok(r) => r,
                Err(err) => return (Err(err), recycled),
            }
        } else {
            if let Err(err) = self.wait_replicated_read_applies(&entry, false) {
                return (Err(err), recycled);
            }
            let had_items = !stored.is_empty();
            let resp = match queue.put_batch_checked(
                self.mutation_check(caller),
                stored,
                max_wait_ms,
                self.clock.as_ref(),
            ) {
                Ok(resp) => resp,
                Err(err) => return (Err(err), recycled),
            };
            // Even an empty put can reap expired waiting messages.
            UNLOGGED_EFFECT.set(true);
            OBSERVED.set(!had_items);
            if max_wait_ms > 0 && had_items {
                self.reaper.register_leader(&entry);
            }
            resp
        };

        out.write_u64(resp.first_seq);
        out.write_u64(resp.last_seq);
        out.write_u64(resp.backlog);
        (Ok(()), recycled)
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_queue_get(
        &self,
        conn_id: u64,
        caller: Caller<'_>,
        flags: u16,
        durable_flag: bool,
        stream_id: u64,
        payload: &[u8],
        out: &mut BinWriter,
        swept: &mut bool,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let consumer_id = r.read_str_slice()?;
        let max_items = r.read_u32()?;
        let wait_ms = r.read_u32()?;
        let visibility_timeout_ms = r.read_u64()?;
        let auto_ack = r.read_bool_u8("auto_ack")?;
        let max_bytes = if r.remaining() > 0 { r.read_u32()? } else { 0 };
        r.finish()?;
        if max_bytes > 0 && max_bytes < 4 {
            return Err(DataError::InvalidFrame(format!(
                "queue get max_bytes ({max_bytes}) is smaller than the 4-byte response header"
            )));
        }

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Queue, Opcode::QueueGet)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::QueueGet, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let guard = if wait_ms > 0 {
            self.register_stream_cancel(conn_id, stream_id)
        } else {
            None
        };
        let cancel_ref = guard.as_ref().map(|g| g.flag.as_ref());

        let PrimitiveBody::Queue(ref queue) = entry.body else {
            unreachable!();
        };

        let fast_acked = (entry.create_params.obj_flags & OBJ_FLAG_SINGLE_READER) != 0 || auto_ack;
        let durable = durable_flag || entry.meta.durable_default;

        // Durable fast-path / auto-ack: peek & resolve blobs -> commit WAL_CMD_QUEUE_ACK_SEQS
        // (piggybacking any pending WAL_CMD_QUEUE_EXPIRE_SEQS) -> pop from `ready` ONLY AFTER WAL
        // commit succeeds! Drop `durable_gate` before waiting!
        if fast_acked && durable {
            let cancelled = || cancel_ref.is_some_and(|flag| flag.load(Ordering::Acquire));
            let clamped_wait = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
            let deadline = if clamped_wait == 0 {
                None
            } else {
                Instant::now().checked_add(Duration::from_millis(u64::from(clamped_wait)))
            };
            let mut waited_in_flight = false;
            loop {
                let predecessor;
                let maybe_enqueued = {
                    let gate = self.durable_gate(&entry)?;
                    if cancelled() {
                        return Err(DataError::Cancelled("queue get cancelled".into()));
                    }
                    predecessor = (!waited_in_flight)
                        .then(|| entry.pending_applies.last_order_key())
                        .flatten();
                    out.clear();
                    let fast_pin = queue.peek_fast_path_tracking_sweep(
                        max_items,
                        max_bytes,
                        self.clock.as_ref(),
                        &self.spiller,
                        out,
                        swept,
                    )?;
                    if !fast_pin.is_empty() {
                        let peeked_seqs = fast_pin.seqs();
                        let mut w = BinWriter::with_capacity(16 + peeked_seqs.len() * 8);
                        w.write_u8(WAL_CMD_QUEUE_ACK_SEQS);
                        w.write_u64(object_id);
                        w.write_u32(peeked_seqs.len() as u32);
                        for &s in peeked_seqs {
                            w.write_u64(s);
                        }
                        let expire_seqs = queue.try_claim_pending_expired_seqs(
                            piggyback_expiry_limit(w.as_slice().len()),
                            peeked_seqs,
                        );
                        let expire_guard = (!expire_seqs.is_empty()).then(|| {
                            OwnedExpireFlushGuard::new(Arc::clone(&entry), expire_seqs.clone())
                        });
                        let owned_pin =
                            OwnedFastPathPin::new(Arc::clone(&entry), fast_pin.into_seqs());
                        let apply_fn = move || {
                            if let Some(eg) = expire_guard {
                                eg.commit();
                            }
                            owned_pin.commit();
                        };
                        let record = queue_wal_with_expiry(w.into_vec(), &expire_seqs);
                        let enqueued = self.enqueue_pipelined_under_gate(
                            &entry,
                            gate,
                            PipelinedWalPayload {
                                prefix: &[],
                                payload: &record,
                            },
                            apply_fn,
                        )?;
                        Some(enqueued)
                    } else {
                        #[cfg(test)]
                        if let Some(apply) = zero_wait::AFTER_EMPTY_PEEK.take() {
                            apply();
                        }
                        None
                    }
                };
                if let Some(enqueued) = maybe_enqueued {
                    self.finish_pipelined_commit(&entry, enqueued)?;
                    return Ok(());
                }
                if let Some(dl) = deadline
                    && !queue.is_closed()
                    && !self.shutdown.load(Ordering::Relaxed)
                {
                    let ready = queue.wait_for_ready_tracking_sweep(
                        dl,
                        self.clock.as_ref(),
                        &self.shutdown,
                        cancel_ref,
                        swept,
                    );
                    self.recheck_grant(caller)?;
                    if ready? {
                        continue;
                    }
                }
                if let Some(key) = predecessor
                    && deadline.is_none_or(|dl| Instant::now() >= dl)
                {
                    waited_in_flight = true;
                    if deadline.is_none() {
                        entry.pending_applies.wait_in_flight(
                            self.log.is_replicated().then_some(self.log.as_ref()),
                        )?;
                    } else {
                        let settled = entry.pending_applies.wait_until(
                            self,
                            Instant::now() + self.log.proposal_timeout(),
                            |inner| {
                                inner.slots.front().is_none_or(|slot| slot.order_key > key)
                                    || cancelled()
                                    || queue.is_closed()
                            },
                        );
                        if queue.is_closed() || self.is_shutdown() {
                            break;
                        }
                        if cancelled() {
                            return Err(DataError::Cancelled("queue get cancelled".into()));
                        }
                        settled?;
                    }
                    self.recheck_grant(caller)?;
                    continue;
                }
                break;
            }
            OBSERVED.set(true);
            out.clear();
            out.write_u32(0);
            return Ok(());
        }

        self.wait_replicated_read_applies(&entry, false)?;
        let delivery_ids = queue.get_tracking_sweep_checked(
            self.mutation_check(caller),
            consumer_id,
            max_items,
            max_bytes,
            wait_ms,
            visibility_timeout_ms,
            auto_ack,
            self.clock.as_ref(),
            &self.spiller,
            &self.shutdown,
            cancel_ref,
            out,
            swept,
        )?;
        if delivery_ids.is_empty() {
            OBSERVED.set(true);
        } else {
            self.reaper.register_leader(&entry);
        }
        // A delivery from a deposed leader must not hide the message until visibility timeout.
        // Its confirmation also serves as the completion stop check so a stopped member gives the
        // newly hidden messages back rather than answering Timeout.
        if self.log.is_replicated() && !delivery_ids.is_empty() {
            if let Err(err) = self.confirm_local_answer(ADMITTED_TERM.get(), &Ok(()), *swept) {
                queue.give_back_refused(&delivery_ids, self.clock.now_ms());
                return Err(err);
            }
            if let Err(stop) = self.log.check_state() {
                queue.give_back_refused(&delivery_ids, self.clock.now_ms());
                COMPLETION_CHECKED.set(true);
                return Err(if *swept {
                    DataError::Timeout(format!("request may have swept expired entries: {stop}"))
                } else {
                    stop
                });
            }
            CONFIRMED.set(true);
            COMPLETION_CHECKED.set(true);
        }
        Ok(())
    }

    fn handle_queue_ack(
        &self,
        caller: Caller<'_>,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let count = r.read_checked_count(8)?;
        let mut dids = Vec::with_capacity(count);
        for _ in 0..count {
            dids.push(r.read_u64()?);
        }
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Queue, Opcode::QueueAck)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::QueueAck, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        let PrimitiveBody::Queue(ref queue) = entry.body else {
            unreachable!();
        };
        let durable = durable_flag || entry.meta.durable_default;
        let acked = if durable {
            let mut deadline = None;
            loop {
                let gate = self.durable_gate(&entry)?;
                let ack_pin = queue.peek_ack_seqs(&dids, self.clock.as_ref());
                if ack_pin.is_empty() {
                    if !ack_pin.skipped_pinned {
                        OBSERVED.set(true);
                        break 0;
                    }
                    let deadline = *deadline
                        .get_or_insert_with(|| Instant::now() + self.log.proposal_timeout());
                    drop(gate);
                    entry.pending_applies.wait_until(self, deadline, |inner| {
                        inner.slots.is_empty() || !queue.has_any_pinned_ack(&dids)
                    })?;
                    continue;
                }
                let acked_seqs = ack_pin.seqs();
                let mut w = BinWriter::with_capacity(16 + acked_seqs.len() * 8);
                w.write_u8(WAL_CMD_QUEUE_ACK_SEQS);
                w.write_u64(object_id);
                w.write_u32(acked_seqs.len() as u32);
                for &s in acked_seqs {
                    w.write_u64(s);
                }
                let expire_seqs = queue.try_claim_pending_expired_seqs(
                    piggyback_expiry_limit(w.as_slice().len()),
                    acked_seqs,
                );
                let expire_guard = (!expire_seqs.is_empty())
                    .then(|| OwnedExpireFlushGuard::new(Arc::clone(&entry), expire_seqs.clone()));
                let owned_pin = OwnedAckPin::new(
                    Arc::clone(&entry),
                    Arc::clone(&self.clock),
                    ack_pin.into_dids_and_seqs(),
                );
                let apply_fn = move || {
                    if let Some(eg) = expire_guard {
                        eg.commit();
                    }
                    owned_pin.commit()
                };
                let record = queue_wal_with_expiry(w.into_vec(), &expire_seqs);
                let enqueued = self.enqueue_pipelined_under_gate(
                    &entry,
                    gate,
                    PipelinedWalPayload {
                        prefix: &[],
                        payload: &record,
                    },
                    apply_fn,
                )?;
                break self.finish_pipelined_commit(&entry, enqueued)?;
            }
        } else {
            queue.ack_checked(self.mutation_check(caller), &dids)?.0
        };
        out.write_u32(acked);
        Ok(())
    }

    fn handle_queue_nack(
        &self,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let count = r.read_checked_count(8)?;
        let mut dids = Vec::with_capacity(count);
        for _ in 0..count {
            dids.push(r.read_u64()?);
        }
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Queue, Opcode::QueueNack)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::QueueNack, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        let PrimitiveBody::Queue(ref queue) = entry.body else {
            unreachable!();
        };
        let requeued =
            queue.nack_checked(self.mutation_check(caller), &dids, self.clock.now_ms())?;
        UNLOGGED_EFFECT.set(true);
        out.write_u32(requeued);
        Ok(())
    }

    fn handle_queue_stats(
        &self,
        caller: Caller<'_>,
        flags: u16,
        follower_read: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Queue, Opcode::QueueStats)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::QueueStats, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        self.wait_replicated_read_applies(&entry, (flags & FLAG_STALE_OK) != 0)?;
        let PrimitiveBody::Queue(ref queue) = entry.body else {
            unreachable!();
        };
        let now_ms = self.clock.now_ms();
        let st = if follower_read {
            queue.stats_readonly(now_ms)
        } else {
            queue.stats(now_ms)
        };
        out.write_u64(st.queued);
        out.write_u64(st.in_flight);
        out.write_u64(st.total_enqueued);
        out.write_u64(st.total_acked);
        out.write_u64(st.total_redelivered);
        out.write_u8(u8::from(st.single_reader));
        out.write_opt_u64(st.oldest_queued_age.map(|age| age.as_millis() as u64));
        out.write_u64(st.total_expired);
        Ok(())
    }

    fn handle_queue_peek(
        &self,
        caller: Caller<'_>,
        flags: u16,
        follower_read: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let after_seq = r.read_opt_u64()?;
        let limit = r.read_u32()?;
        let preview_bytes = r.read_u32()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Queue, Opcode::QueuePeek)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::QueuePeek, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        self.wait_replicated_read_applies(&entry, (flags & FLAG_STALE_OK) != 0)?;
        let PrimitiveBody::Queue(ref queue) = entry.body else {
            unreachable!();
        };
        let res = queue.peek_into_writer(
            after_seq,
            limit,
            preview_bytes,
            self.clock.now_ms(),
            !follower_read,
            &self.spiller,
            out,
        );
        if !entry.reaper_registered() && queue.has_peek_index() {
            self.reaper.register_leader(&entry);
        }
        res
    }

    // -----------------------------------------------------------------------
    // Dict (0x03xx)
    // -----------------------------------------------------------------------

    fn handle_dict_get(
        &self,
        caller: Caller<'_>,
        flags: u16,
        stale_ok: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let count = r.read_checked_count(4)?;
        let mut keys = Vec::with_capacity(count);
        for _ in 0..count {
            keys.push(r.read_bytes_slice()?);
        }
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Dict, Opcode::DictGet)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) && !stale_ok {
            let resp = self.forward_object_op(&entry, Opcode::DictGet, flags, payload)?;
            // Refresh local cache from authoritative home-leader response.
            let mut rr = BinReader::new(&resp);
            if let Ok(rcount) = rr.read_checked_count(1)
                && rcount == keys.len()
            {
                for &k in &keys {
                    if let Ok(present) = rr.read_u8() {
                        if present == 1
                            && let (Ok(ver), Ok(val)) = (rr.read_u64(), rr.read_bytes_slice())
                            && let Ok(sv) = self.spiller.store_slice(val)
                        {
                            dict.apply_cache_put(k.to_vec(), sv, ver);
                        } else if present == 0 {
                            dict.apply_cache_delete(k);
                        }
                    }
                }
            }
            out.write_raw(&resp);
            return Ok(());
        }

        self.wait_replicated_read_applies(&entry, stale_ok)?;
        dict.get_batch_into_writer(&keys, &self.spiller, out)
    }

    fn handle_dict_put(
        &self,
        caller: Caller<'_>,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let count = r.read_checked_count(8)?;
        let mut raw_pairs = Vec::with_capacity(count);
        for _ in 0..count {
            let k = r.read_bytes_slice()?;
            let v = r.read_bytes_slice()?;
            if k.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN || v.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN {
                return Err(DataError::InvalidArgument(format!(
                    "DictPut entry exceeds max single-item size {MAX_SINGLE_ITEM_PAYLOAD_LEN}"
                )));
            }
            raw_pairs.push((k, v));
        }
        // Validate trailing bytes AND object kind BEFORE spilling anything to BlobStore!
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Dict, Opcode::DictPut)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::DictPut, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let Ok(ver) = rr.read_u64() {
                for (k, v) in raw_pairs {
                    if let Ok(sv) = self.spiller.store_slice(v) {
                        dict.apply_cache_put(k.to_vec(), sv, ver);
                    }
                }
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let mut pairs = Vec::with_capacity(raw_pairs.len());
        for (k, v) in raw_pairs {
            pairs.push((k.to_vec(), self.spiller.store_slice(v)?));
        }

        let now_ms = self.clock.now_ms();
        let durable = durable_flag || entry.meta.durable_default;
        let (version, written) = if durable && !pairs.is_empty() {
            let inline = self.inline_wal_values();
            let est_bytes: usize = pairs
                .iter()
                .map(|(k, v)| {
                    4 + k.len()
                        + if !inline && v.is_spilled() {
                            38
                        } else {
                            5 + v.byte_len()
                        }
                })
                .sum();
            let mut w = BinWriter::with_capacity(24 + est_bytes);
            w.write_u8(WAL_CMD_DICT_PUT);
            w.write_u64(object_id);
            w.write_u64(now_ms);
            w.write_u32(pairs.len() as u32);
            for (k, v) in &pairs {
                w.write_bytes(k);
                self.spiller.encode_wal_value(v, inline, &mut w)?;
            }
            let entry_clone = Arc::clone(&entry);
            self.commit_ordered_durable(&entry, w.as_slice(), move || {
                let PrimitiveBody::Dict(ref d) = entry_clone.body else {
                    unreachable!();
                };
                d.put_batch(pairs, now_ms)
            })?
        } else {
            self.wait_replicated_read_applies(&entry, false)?;
            let is_empty = pairs.is_empty();
            let res = dict.put_batch_checked(self.mutation_check(caller), pairs, now_ms)?;
            OBSERVED.set(is_empty);
            res
        };
        out.write_u64(version);
        out.write_u32(written);
        Ok(())
    }

    fn handle_dict_delete(
        &self,
        caller: Caller<'_>,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let count = r.read_checked_count(4)?;
        let mut keys = Vec::with_capacity(count);
        for _ in 0..count {
            keys.push(r.read_bytes_vec()?);
        }
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Dict, Opcode::DictDelete)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::DictDelete, flags, payload)?;
            for k in &keys {
                dict.apply_cache_delete(k);
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let now_ms = self.clock.now_ms();
        let durable = durable_flag || entry.meta.durable_default;
        let (deleted, version) = if durable && !keys.is_empty() {
            let mut w = BinWriter::with_capacity(32 + keys.len() * 16);
            w.write_u8(WAL_CMD_DICT_DELETE);
            w.write_u64(object_id);
            w.write_u64(now_ms);
            w.write_u32(keys.len() as u32);
            for k in &keys {
                w.write_bytes(k);
            }
            let entry_clone = Arc::clone(&entry);
            self.commit_ordered_durable(&entry, w.as_slice(), move || {
                let PrimitiveBody::Dict(ref d) = entry_clone.body else {
                    unreachable!();
                };
                d.delete_batch(&keys, now_ms)
            })?
        } else {
            self.wait_replicated_read_applies(&entry, false)?;
            let res = dict.delete_batch_checked(self.mutation_check(caller), &keys, now_ms)?;
            OBSERVED.set(keys.is_empty());
            res
        };
        out.write_u32(deleted);
        out.write_u64(version);
        Ok(())
    }

    fn handle_dict_cas(
        &self,
        caller: Caller<'_>,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let key = r.read_bytes_vec()?;
        let expected = r.read_opt_bytes()?;
        let new_value = r.read_opt_bytes()?;
        r.finish()?;

        if key.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN
            || new_value
                .as_ref()
                .is_some_and(|v| v.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN)
        {
            return Err(DataError::InvalidArgument(format!(
                "DictCas key/value exceeds max single-item size {MAX_SINGLE_ITEM_PAYLOAD_LEN}"
            )));
        }

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Dict, Opcode::DictCas)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::DictCas, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let (Ok(swapped), Ok(ver)) = (rr.read_u8(), rr.read_u64())
                && swapped == 1
            {
                match &new_value {
                    Some(v) => {
                        if let Ok(sv) = self.spiller.store_slice(v) {
                            dict.apply_cache_put(key, sv, ver);
                        }
                    }
                    None => dict.apply_cache_delete(&key),
                }
            }
            out.write_raw(&resp);
            return Ok(());
        }

        // Pre-spill candidate value ONCE (avoids double spilling on durable CAS!).
        let stored_new = match &new_value {
            Some(bytes) => Some(self.spiller.store_slice(bytes)?),
            None => None,
        };

        let now_ms = self.clock.now_ms();
        let durable = durable_flag || entry.meta.durable_default;
        let resp = if durable {
            let mut gate = self.durable_gate(&entry)?;
            entry.pending_applies.wait_empty(self)?;
            match dict.preview_cas(&key, expected.as_deref(), &self.spiller)? {
                DictCasPreview::Mismatch { version, current } => {
                    OBSERVED.set(true);
                    crate::proto::DictCasResp {
                        swapped: false,
                        version,
                        current,
                    }
                }
                DictCasPreview::Match => {
                    self.ensure_object_logged(&entry)?;
                    let mut w = BinWriter::with_capacity(64);
                    match &stored_new {
                        Some(sv) => {
                            w.write_u8(WAL_CMD_DICT_PUT);
                            w.write_u64(object_id);
                            w.write_u64(now_ms);
                            w.write_u32(1);
                            w.write_bytes(&key);
                            self.spiller
                                .encode_wal_value(sv, self.inline_wal_values(), &mut w)?;
                        }
                        None => {
                            w.write_u8(WAL_CMD_DICT_DELETE);
                            w.write_u64(object_id);
                            w.write_u64(now_ms);
                            w.write_u32(1);
                            w.write_bytes(&key);
                        }
                    }
                    let version =
                        self.commit_serial(&entry, &mut gate, w.as_slice(), move |body| {
                            let PrimitiveBody::Dict(dict) = body else {
                                unreachable!()
                            };
                            dict.apply_cas_swap(key, stored_new, now_ms)
                        })?;
                    crate::proto::DictCasResp {
                        swapped: true,
                        version,
                        current: new_value,
                    }
                }
            }
        } else {
            dict.cas_with_stored_checked(
                self.mutation_check(caller),
                key,
                expected.as_deref(),
                stored_new,
                new_value,
                now_ms,
                &self.spiller,
            )?
        };

        out.write_u8(u8::from(resp.swapped));
        out.write_u64(resp.version);
        out.write_opt_bytes(resp.current.as_deref());
        Ok(())
    }

    fn handle_dict_keys(
        &self,
        caller: Caller<'_>,
        flags: u16,
        stale_ok: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let prefix = r.read_bytes_slice()?;
        let cursor = r.read_u64()?;
        let limit = r.read_u32()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Dict, Opcode::DictKeys)?;
        if entry.is_remote_global(&self.cfg.region_name) && !stale_ok {
            let resp = self.forward_object_op(&entry, Opcode::DictKeys, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        self.wait_replicated_read_applies(&entry, stale_ok)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };
        let resp = dict.keys(prefix, cursor, limit);
        out.write_u64(resp.next_cursor);
        out.write_u8(u8::from(resp.done));
        out.write_u64(resp.total_len);
        out.write_u32(resp.keys.len() as u32);
        for k in resp.keys {
            out.write_bytes(&k);
        }
        Ok(())
    }

    fn handle_dict_scan(
        &self,
        caller: Caller<'_>,
        flags: u16,
        stale_ok: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let prefix = r.read_bytes_slice()?;
        let after_key = r.read_opt_bytes_slice()?;
        let limit = r.read_u32()?;
        let preview_bytes = r.read_u32()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Dict, Opcode::DictScan)?;
        if entry.is_remote_global(&self.cfg.region_name) && !stale_ok {
            let resp = self.forward_object_op(&entry, Opcode::DictScan, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        self.wait_replicated_read_applies(&entry, stale_ok)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };
        let now_ms = self.clock.now_ms();
        let res = dict.scan_into_writer(
            prefix,
            after_key,
            limit,
            preview_bytes,
            now_ms,
            &self.spiller,
            out,
        );
        if dict.has_scan_index() {
            self.reaper.register_local(&entry);
        }
        res
    }

    fn handle_dict_tx(
        &self,
        caller: Caller<'_>,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let rc = r.read_checked_count(12)?;
        let mut read_checks = Vec::with_capacity(rc);
        for _ in 0..rc {
            let k = r.read_bytes_vec()?;
            let expected_ver = r.read_u64()?;
            read_checks.push((k, expected_ver));
        }
        let wc = r.read_checked_count(5)?;
        let mut raw_writes: Vec<(&[u8], Option<&[u8]>)> = Vec::with_capacity(wc);
        for _ in 0..wc {
            let op = r.read_u8()?;
            let key = r.read_bytes_slice()?;
            if key.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN {
                return Err(DataError::InvalidArgument(format!(
                    "DictTx key exceeds max single-item size {MAX_SINGLE_ITEM_PAYLOAD_LEN}"
                )));
            }
            match op {
                1 => {
                    let value = r.read_bytes_slice()?;
                    if value.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN {
                        return Err(DataError::InvalidArgument(format!(
                            "DictTx value exceeds max single-item size {MAX_SINGLE_ITEM_PAYLOAD_LEN}"
                        )));
                    }
                    raw_writes.push((key, Some(value)));
                }
                2 => {
                    raw_writes.push((key, None));
                }
                other => {
                    return Err(DataError::InvalidFrame(format!(
                        "invalid DictTx write op {other}"
                    )));
                }
            }
        }
        r.finish()?;

        let entry = self.lookup_object_kind(caller, object_id, ObjectKind::Dict, Opcode::DictTx)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::DictTx, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let (Ok(committed), Ok(ver)) = (rr.read_u8(), rr.read_u64())
                && committed == 1
            {
                for (key, maybe_val) in raw_writes {
                    match maybe_val {
                        Some(val) => {
                            if let Ok(sv) = self.spiller.store_slice(val) {
                                dict.apply_cache_put(key.to_vec(), sv, ver);
                            }
                        }
                        None => dict.apply_cache_delete(key),
                    }
                }
            }
            out.write_raw(&resp);
            return Ok(());
        }

        // Pre-spill all Put values ONCE (avoids double spilling for WAL + memory!).
        let mut prepared = Vec::with_capacity(raw_writes.len());
        for (key, maybe_val) in raw_writes {
            match maybe_val {
                Some(val) => {
                    prepared.push(PreparedDictTxWrite::Put(
                        key.to_vec(),
                        self.spiller.store_slice(val)?,
                    ));
                }
                None => prepared.push(PreparedDictTxWrite::Delete(key.to_vec())),
            }
        }

        let now_ms = self.clock.now_ms();
        let durable = durable_flag || entry.meta.durable_default;
        let new_version = if durable {
            let mut gate = self.durable_gate(&entry)?;
            entry.pending_applies.wait_empty(self)?;
            dict.validate_tx(&read_checks)?;
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(64 + prepared.len() * 32);
            w.write_u8(WAL_CMD_DICT_TX);
            w.write_u64(object_id);
            w.write_u64(now_ms);
            w.write_u32(prepared.len() as u32);
            let inline = self.inline_wal_values();
            for item in &prepared {
                match item {
                    PreparedDictTxWrite::Put(key, sv) => {
                        w.write_u8(1);
                        w.write_bytes(key);
                        self.spiller.encode_wal_value(sv, inline, &mut w)?;
                    }
                    PreparedDictTxWrite::Delete(key) => {
                        w.write_u8(2);
                        w.write_bytes(key);
                    }
                }
            }
            self.commit_serial(&entry, &mut gate, w.as_slice(), move |body| {
                let PrimitiveBody::Dict(dict) = body else {
                    unreachable!()
                };
                dict.apply_prepared_tx(prepared, now_ms)
            })?
        } else {
            dict.tx_prepared_checked(self.mutation_check(caller), &read_checks, prepared, now_ms)?
        };

        out.write_u8(1);
        out.write_u64(new_version);
        Ok(())
    }

    fn handle_dict_len(
        &self,
        caller: Caller<'_>,
        flags: u16,
        stale_ok: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Dict, Opcode::DictLen)?;
        if entry.is_remote_global(&self.cfg.region_name) && !stale_ok {
            let resp = self.forward_object_op(&entry, Opcode::DictLen, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        self.wait_replicated_read_applies(&entry, stale_ok)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };
        out.write_u64(dict.len());
        Ok(())
    }

    fn handle_dict_clear(
        &self,
        caller: Caller<'_>,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Dict, Opcode::DictClear)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::DictClear, flags, payload)?;
            dict.clear(self.clock.now_ms());
            out.write_raw(&resp);
            return Ok(());
        }

        let now_ms = self.clock.now_ms();
        let durable = durable_flag || entry.meta.durable_default;
        let (cleared, version) = if durable {
            let mut gate = self.durable_gate(&entry)?;
            entry.pending_applies.wait_empty(self)?;
            if dict.is_empty() {
                OBSERVED.set(true);
                (0, dict.version())
            } else {
                self.ensure_object_logged(&entry)?;
                let mut w = BinWriter::with_capacity(24);
                w.write_u8(WAL_CMD_DICT_CLEAR);
                w.write_u64(object_id);
                w.write_u64(now_ms);
                self.commit_serial(&entry, &mut gate, w.as_slice(), move |body| {
                    let PrimitiveBody::Dict(dict) = body else {
                        unreachable!()
                    };
                    dict.clear(now_ms)
                })?
            }
        } else {
            dict.clear_checked(self.mutation_check(caller), now_ms)?
        };
        out.write_u64(cleared);
        out.write_u64(version);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Counter (0x04xx)
    // -----------------------------------------------------------------------

    fn handle_counter_add(
        &self,
        caller: Caller<'_>,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let delta = r.read_i64()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Counter, Opcode::CounterAdd)?;
        #[cfg(test)]
        if let Some(pause) = abandoned::AFTER_ADD_LOOKUP.take() {
            pause();
        }
        let PrimitiveBody::Counter(ref counter) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::CounterAdd, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let Ok(val) = rr.read_i64() {
                counter.apply_cache_value(val);
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let durable = durable_flag || entry.meta.durable_default;
        let val = if durable {
            let wal = encode_counter_add_wal(object_id, delta);
            #[cfg(test)]
            if let Some(hook) = self.before_burst_or_add_gate.get() {
                hook(object_id, false);
            }
            let mut gate = self.durable_gate(&entry)?;
            if counter
                .is_safe_to_pipeline_add_with_pending(delta, entry.pending_applies.pending_count())
            {
                let entry_clone = Arc::clone(&entry);
                let enqueued = self.enqueue_pipelined_under_gate(
                    &entry,
                    gate,
                    PipelinedWalPayload {
                        prefix: &[],
                        payload: &wal,
                    },
                    move || {
                        let PrimitiveBody::Counter(ref c) = entry_clone.body else {
                            unreachable!();
                        };
                        c.add(delta)
                    },
                )?;
                self.finish_pipelined_commit(&entry, enqueued)?
                    .map_err(|err| entry.logged_counter_error(self.log.is_replicated(), err))?
            } else {
                entry.pending_applies.wait_empty(self)?;
                counter.validate_add(delta)?;
                self.ensure_object_logged(&entry)?;
                self.commit_serial(&entry, &mut gate, &wal, move |body| {
                    let PrimitiveBody::Counter(counter) = body else {
                        unreachable!()
                    };
                    counter.add(delta)
                })?
                .map_err(|err| entry.logged_counter_error(self.log.is_replicated(), err))?
            }
        } else {
            counter.add_checked(self.mutation_check(caller), delta)?
        };
        out.write_i64(val);
        Ok(())
    }

    fn handle_counter_get(
        &self,
        caller: Caller<'_>,
        flags: u16,
        stale_ok: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Counter, Opcode::CounterGet)?;
        let PrimitiveBody::Counter(ref counter) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) && !stale_ok {
            let resp = self.forward_object_op(&entry, Opcode::CounterGet, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let Ok(val) = rr.read_i64() {
                counter.apply_cache_value(val);
            }
            out.write_raw(&resp);
            return Ok(());
        }
        self.wait_replicated_read_applies(&entry, stale_ok)?;
        out.write_i64(counter.get());
        Ok(())
    }

    fn handle_counter_set(
        &self,
        caller: Caller<'_>,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let value = r.read_i64()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Counter, Opcode::CounterSet)?;
        let PrimitiveBody::Counter(ref counter) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::CounterSet, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let (Ok(_prev), Ok(val)) = (rr.read_i64(), rr.read_i64()) {
                counter.apply_cache_value(val);
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let durable = durable_flag || entry.meta.durable_default;
        let (prev, val) = if durable {
            let mut gate = self.durable_gate(&entry)?;
            entry.pending_applies.wait_empty(self)?;
            counter.validate_set(value)?;
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(24);
            w.write_u8(WAL_CMD_COUNTER_SET);
            w.write_u64(object_id);
            w.write_i64(value);
            self.commit_serial(&entry, &mut gate, w.as_slice(), move |body| {
                let PrimitiveBody::Counter(counter) = body else {
                    unreachable!()
                };
                counter.set(value)
            })?
            .map_err(|err| entry.logged_counter_error(self.log.is_replicated(), err))?
        } else {
            counter.set_checked(self.mutation_check(caller), value)?
        };
        out.write_i64(prev);
        out.write_i64(val);
        Ok(())
    }

    fn handle_counter_cas(
        &self,
        caller: Caller<'_>,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let expected = r.read_i64()?;
        let new_value = r.read_i64()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Counter, Opcode::CounterCas)?;
        let PrimitiveBody::Counter(ref counter) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::CounterCas, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let (Ok(_swapped), Ok(cur)) = (rr.read_u8(), rr.read_i64()) {
                counter.apply_cache_value(cur);
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let durable = durable_flag || entry.meta.durable_default;
        let resp = if durable {
            let mut gate = self.durable_gate(&entry)?;
            entry.pending_applies.wait_empty(self)?;
            match counter.preview_cas(expected, new_value)? {
                CounterCasPreview::Mismatch(cur) => {
                    OBSERVED.set(true);
                    crate::proto::CounterCasResp {
                        swapped: false,
                        current_value: cur,
                    }
                }
                CounterCasPreview::Match(checked) => {
                    self.ensure_object_logged(&entry)?;
                    let mut w = BinWriter::with_capacity(24);
                    w.write_u8(WAL_CMD_COUNTER_SET);
                    w.write_u64(object_id);
                    w.write_i64(checked);
                    let (_, val) = self
                        .commit_serial(&entry, &mut gate, w.as_slice(), move |body| {
                            let PrimitiveBody::Counter(counter) = body else {
                                unreachable!()
                            };
                            counter.set(checked)
                        })?
                        .map_err(|err| entry.logged_counter_error(self.log.is_replicated(), err))?;
                    crate::proto::CounterCasResp {
                        swapped: true,
                        current_value: val,
                    }
                }
            }
        } else {
            counter.cas_checked(self.mutation_check(caller), expected, new_value)?
        };
        out.write_u8(u8::from(resp.swapped));
        out.write_i64(resp.current_value);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Lock / RLock / RWLock (0x05xx) — ALWAYS durable!
    // -----------------------------------------------------------------------

    fn handle_lock_acquire(
        &self,
        conn_id: u64,
        caller: Caller<'_>,
        flags: u16,
        stream_id: u64,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let holder_id = r.read_str_slice()?;
        let mode_raw = r.read_u8()?;
        let mode = LockMode::from_u8(mode_raw)
            .ok_or_else(|| DataError::InvalidArgument(format!("unknown lock mode {mode_raw}")))?;
        let ttl_ms = r.read_u64()?;
        let wait_ms = r.read_u32()?;
        r.finish()?;

        let entry = self.lookup_lock_object(caller, object_id, Opcode::LockAcquire)?;
        let holder_session_id = parse_session_holder_id(holder_id);
        if entry.meta.reserved_namespace && holder_session_id.is_some() {
            return Err(DataError::InvalidArgument(
                "session-bound lock holders are not permitted in reserved namespaces".into(),
            ));
        }
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::LockAcquire, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let guard = if wait_ms > 0 {
            self.register_stream_cancel(conn_id, stream_id)
        } else {
            None
        };
        let cancel_ref = guard.as_ref().map(|g| g.flag.as_ref());

        let PrimitiveBody::Lock(ref lock) = entry.body else {
            unreachable!();
        };

        let clamped_wait = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
        let deadline = if clamped_wait == 0 {
            None
        } else {
            Instant::now().checked_add(Duration::from_millis(u64::from(clamped_wait)))
        };

        // WAL-before-mutate lock acquisition: hold `session_lifecycle_gate.read()` (for
        // session-bound holders) and `durable_gate` ONLY during session validation + preview +
        // WAL commit + commit_acquire + attach_lock, NEVER while parked waiting for contention
        // to clear!
        // Lock order: `session_lifecycle_gate` -> `entry.durable_gate` -> `self.sessions` / `lock`.
        let resp = loop {
            let _session_gate = holder_session_id.map(|_| {
                self.session_lifecycle_gate
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
            });
            if let Some(sid) = holder_session_id {
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .validate_active_session(sid, self.clock.now_ms())?;
            }
            let _gate = self.durable_gate(&entry)?;
            let _commit_guard = lock.begin_commit_guard();
            match lock.preview_acquire(
                holder_id,
                mode,
                ttl_ms,
                self.clock.now_ms(),
                &self.shutdown,
                cancel_ref,
            ) {
                Ok(plan) => {
                    // Locks ALWAYS commit durably through the WAL + regional quorum BEFORE
                    // mutating in-memory grants or advancing `fencing_token`!
                    self.ensure_object_logged(&entry)?;
                    let mut w = BinWriter::with_capacity(48 + holder_id.len());
                    w.write_u8(WAL_CMD_LOCK_GRANT);
                    w.write_u64(object_id);
                    w.write_str(holder_id);
                    w.write_u8(plan.mode as u8);
                    w.write_u64(plan.ttl_ms);
                    w.write_u64(plan.now_ms);
                    self.commit_wal_bytes(w.as_slice())?;
                    let granted = entry.pending_applies.apply(|| {
                        let granted = lock.commit_acquire(holder_id, plan)?;
                        self.reaper.register_leader(&entry);
                        if let Some(sid) = holder_session_id
                            && let Err(err) = self
                                .sessions
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .attach_lock(
                                    sid,
                                    object_id,
                                    holder_id.to_owned(),
                                    granted.fencing_token,
                                )
                        {
                            lock.force_release_holder(
                                holder_id,
                                granted.fencing_token,
                                self.clock.now_ms(),
                            );
                            return Err(err);
                        }
                        Ok(granted)
                    })?;
                    break granted;
                }
                Err(contended @ DataError::LockContended { .. })
                    if deadline.is_some_and(|dl| Instant::now() < dl) =>
                {
                    drop(_commit_guard);
                    drop(_gate);
                    drop(_session_gate);
                    let retry = lock.wait_until_retryable(
                        holder_id,
                        mode,
                        deadline.unwrap(),
                        contended,
                        self.clock.as_ref(),
                        &self.shutdown,
                        cancel_ref,
                    );
                    self.recheck_grant(caller)?;
                    retry?;
                }
                Err(err) => return Err(err),
            }
        };

        out.write_u64(resp.fencing_token);
        out.write_u64(resp.expires_at_ms);
        out.write_u32(resp.reentrant_depth);
        Ok(())
    }

    fn handle_lock_release(
        &self,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let holder_id = r.read_str_slice()?;
        let fencing_token = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_lock_object(caller, object_id, Opcode::LockRelease)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::LockRelease, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let PrimitiveBody::Lock(ref lock) = entry.body else {
            unreachable!();
        };
        let holder_session_id = parse_session_holder_id(holder_id);
        let _session_gate = holder_session_id.map(|_| {
            self.session_lifecycle_gate
                .read()
                .unwrap_or_else(|e| e.into_inner())
        });
        if let Some(sid) = holder_session_id {
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .validate_active_session(sid, self.clock.now_ms())?;
        }
        let _gate = self.durable_gate(&entry)?;
        let _commit_guard = lock.begin_commit_guard();
        let now_ms = self.clock.now_ms();
        let _ = lock.preview_release(holder_id, fencing_token, now_ms)?;

        self.ensure_object_logged(&entry)?;
        let mut w = BinWriter::with_capacity(48 + holder_id.len());
        w.write_u8(WAL_CMD_LOCK_RELEASE);
        w.write_u64(object_id);
        w.write_str(holder_id);
        w.write_u64(fencing_token);
        w.write_u64(now_ms);
        self.commit_wal_bytes(w.as_slice())?;
        let remaining_depth = entry.pending_applies.apply(|| {
            let remaining_depth = lock.commit_release(holder_id, fencing_token, now_ms)?;
            if remaining_depth == 0
                && let Some(sid) = holder_session_id
            {
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .detach_lock(sid, object_id, holder_id);
            }
            Ok::<_, DataError>(remaining_depth)
        })?;

        out.write_u32(remaining_depth);
        Ok(())
    }

    fn handle_lock_renew(
        &self,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let holder_id = r.read_str_slice()?;
        let fencing_token = r.read_u64()?;
        let ttl_ms = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_lock_object(caller, object_id, Opcode::LockRenew)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::LockRenew, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let PrimitiveBody::Lock(ref lock) = entry.body else {
            unreachable!();
        };
        let holder_session_id = parse_session_holder_id(holder_id);
        let _session_gate = holder_session_id.map(|_| {
            self.session_lifecycle_gate
                .read()
                .unwrap_or_else(|e| e.into_inner())
        });
        if let Some(sid) = holder_session_id {
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .validate_active_session(sid, self.clock.now_ms())?;
        }
        let _gate = self.durable_gate(&entry)?;
        let _commit_guard = lock.begin_commit_guard();
        let plan = lock.preview_renew(holder_id, fencing_token, ttl_ms, self.clock.now_ms())?;

        self.ensure_object_logged(&entry)?;
        let mut w = BinWriter::with_capacity(48 + holder_id.len());
        w.write_u8(WAL_CMD_LOCK_RENEW);
        w.write_u64(object_id);
        w.write_str(holder_id);
        w.write_u64(plan.fencing_token);
        w.write_u64(plan.ttl_ms);
        w.write_u64(plan.now_ms);
        self.commit_wal_bytes(w.as_slice())?;
        let resp = entry
            .pending_applies
            .apply(|| lock.commit_renew(holder_id, plan))?;

        out.write_u64(resp.fencing_token);
        out.write_u64(resp.expires_at_ms);
        Ok(())
    }

    fn handle_lock_check(
        &self,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let holder_id = r.read_str_slice()?;
        let fencing_token = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_lock_object(caller, object_id, Opcode::LockCheck)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::LockCheck, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let PrimitiveBody::Lock(ref lock) = entry.body else {
            unreachable!();
        };
        let resp = lock.check(holder_id, fencing_token, self.clock.now_ms())?;
        out.write_u64(resp.fencing_token);
        out.write_u64(resp.expires_at_ms);
        out.write_u32(resp.reentrant_depth);
        out.write_u8(u8::from(resp.recall_pending));
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Future (0x06xx) — ALWAYS durable!
    // -----------------------------------------------------------------------

    fn handle_future_resolve(
        &self,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let write_token = r.read_u128()?;
        let is_error = r.read_bool_u8("is_error")?;
        let error_code = r.read_u32()?;
        let val_slice = r.read_bytes_slice()?;
        r.finish()?;

        if val_slice.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN {
            return Err(DataError::InvalidArgument(format!(
                "FutureResolve payload {} exceeds max single-item size {MAX_SINGLE_ITEM_PAYLOAD_LEN}",
                val_slice.len()
            )));
        }

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Future, Opcode::FutureResolve)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::FutureResolve, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let PrimitiveBody::Future(ref fut) = entry.body else {
            unreachable!();
        };
        let _gate = self.durable_gate(&entry)?;
        // Validate token & unresolved state BEFORE spilling blob or mutating/waking waiters!
        fut.validate_resolve(write_token)?;
        let stored = self.spiller.store_slice(val_slice)?;
        let resolved_at_ms = self.clock.now_ms();

        // Futures ALWAYS commit durably through WAL + quorum BEFORE mutating state or waking
        // `await` / `subscribe` waiters!
        self.ensure_object_logged(&entry)?;
        let mut w = BinWriter::with_capacity(64 + stored.byte_len().min(4096));
        w.write_u8(WAL_CMD_FUTURE_RESOLVE);
        w.write_u64(object_id);
        w.write_u64(resolved_at_ms);
        w.write_u8(u8::from(is_error));
        w.write_u32(error_code);
        self.spiller
            .encode_wal_value(&stored, self.inline_wal_values(), &mut w)?;
        self.commit_wal_bytes(w.as_slice())?;
        entry
            .pending_applies
            .apply(|| fut.commit_resolve(resolved_at_ms, is_error, error_code, stored));

        out.write_u64(resolved_at_ms);
        Ok(())
    }

    fn handle_future_await(
        &self,
        conn_id: u64,
        caller: Caller<'_>,
        flags: u16,
        stream_id: u64,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let read_token = r.read_u128()?;
        let wait_ms = r.read_u32()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(caller, object_id, ObjectKind::Future, Opcode::FutureAwait)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::FutureAwait, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let guard = if wait_ms > 0 {
            self.register_stream_cancel(conn_id, stream_id)
        } else {
            None
        };
        let cancel_ref = guard.as_ref().map(|g| g.flag.as_ref());

        let PrimitiveBody::Future(ref fut) = entry.body else {
            unreachable!();
        };
        let resp = fut.await_result(
            read_token,
            wait_ms,
            &self.spiller,
            &self.shutdown,
            cancel_ref,
        )?;
        if wait_ms > 0 {
            self.recheck_grant(caller)?;
        }
        out.write_u8(u8::from(resp.resolved));
        out.write_u8(u8::from(resp.is_error));
        out.write_u32(resp.error_code);
        out.write_bytes(&resp.payload);
        Ok(())
    }

    fn handle_future_subscribe(
        &self,
        conn_id: u64,
        caller: Caller<'_>,
        flags: u16,
        stream_id: u64,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let read_token = r.read_u128()?;
        let subscriber_id = r.read_str_slice()?;
        let wait_ms = r.read_u32()?;
        r.finish()?;

        let entry = self.lookup_object_kind(
            caller,
            object_id,
            ObjectKind::Future,
            Opcode::FutureSubscribe,
        )?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(&entry, Opcode::FutureSubscribe, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let PrimitiveBody::Future(ref fut) = entry.body else {
            unreachable!();
        };
        // Persist new subscriber registrations BEFORE mutating `subscribers`, then release
        // `durable_gate` BEFORE blocking in `wait_delivery` so `FutureResolve` never deadlocks!
        let (delivery_id, already_acked) = {
            let _gate = self.durable_gate(&entry)?;
            match fut.plan_subscriber(read_token, subscriber_id)? {
                FutureSubscribePlan::Existing { delivery_id, acked } => {
                    OBSERVED.set(true);
                    (delivery_id, acked)
                }
                FutureSubscribePlan::New { delivery_id } => {
                    self.ensure_object_logged(&entry)?;
                    let mut w = BinWriter::with_capacity(32 + subscriber_id.len());
                    w.write_u8(WAL_CMD_FUTURE_SUBSCRIBE);
                    w.write_u64(object_id);
                    w.write_str(subscriber_id);
                    w.write_u64(delivery_id);
                    self.commit_wal_bytes(w.as_slice())?;
                    if let Err(err) = entry
                        .pending_applies
                        .apply(|| fut.commit_subscriber(subscriber_id.to_owned(), delivery_id))
                    {
                        // Exhausted subscriber ID: deterministic post-commit rejection with no
                        // registration effect.
                        PROPOSED.set(false);
                        return Err(err);
                    }
                    (delivery_id, false)
                }
            }
        };

        if already_acked {
            out.write_u8(0);
            out.write_u64(0);
            out.write_u8(0);
            out.write_u32(0);
            out.write_bytes(&[]);
            return Ok(());
        }

        let guard = if wait_ms > 0 {
            self.register_stream_cancel(conn_id, stream_id)
        } else {
            None
        };
        let cancel_ref = guard.as_ref().map(|g| g.flag.as_ref());

        let resp = fut.wait_delivery(
            subscriber_id,
            delivery_id,
            wait_ms,
            &self.spiller,
            &self.shutdown,
            cancel_ref,
        )?;
        if wait_ms > 0 {
            self.recheck_grant(caller)?;
        }
        out.write_u8(u8::from(resp.delivered));
        out.write_u64(resp.delivery_id);
        out.write_u8(u8::from(resp.is_error));
        out.write_u32(resp.error_code);
        out.write_bytes(&resp.payload);
        Ok(())
    }

    fn handle_future_ack_notification(
        &self,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let delivery_id = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_object_kind(
            caller,
            object_id,
            ObjectKind::Future,
            Opcode::FutureAckNotification,
        )?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp =
                self.forward_object_op(&entry, Opcode::FutureAckNotification, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let PrimitiveBody::Future(ref fut) = entry.body else {
            unreachable!();
        };
        let _gate = self.durable_gate(&entry)?;
        let acked = if fut.can_ack_notification(delivery_id) {
            self.ensure_object_logged(&entry)?;
            let mut w = BinWriter::with_capacity(24);
            w.write_u8(WAL_CMD_FUTURE_ACK);
            w.write_u64(object_id);
            w.write_u64(delivery_id);
            self.commit_wal_bytes(w.as_slice())?;
            entry
                .pending_applies
                .apply(|| fut.ack_notification(delivery_id))
        } else {
            OBSERVED.set(true);
            false
        };
        out.write_u8(u8::from(acked));
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Replication & Cross-Region Sync (0x07xx)
    // -----------------------------------------------------------------------

    fn handle_sync_dict_delta(
        &self,
        caller: Caller<'_>,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        authorize_sync(caller, Opcode::SyncDictDelta)?;

        let mut r = BinReader::new(payload);
        let namespace = r.read_string()?;
        let name = r.read_string()?;
        let _source_region_id = r.read_u32()?;
        let entry_count = r.read_checked_count(25)?;
        let mut deltas = Vec::with_capacity(entry_count);
        for _ in 0..entry_count {
            let key = r.read_bytes_vec()?;
            let deleted = r.read_bool_u8("deleted")?;
            let hlc_ms = r.read_u64()?;
            let logical = r.read_u32()?;
            let region_id = r.read_u32()?;
            let value = r.read_bytes_vec()?;
            if key.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN || value.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN
            {
                return Err(DataError::InvalidArgument(format!(
                    "SyncDictDelta entry exceeds max single-item size {MAX_SINGLE_ITEM_PAYLOAD_LEN}"
                )));
            }
            deltas.push(DictDeltaEntry {
                key,
                deleted,
                hlc_ms,
                logical,
                region_id,
                value,
            });
        }
        r.finish()?;

        if name.is_empty() {
            return Err(DataError::InvalidArgument(
                "SyncDictDelta requires a named Dict".into(),
            ));
        }

        // The entry the open resolved: its number alone can come to name another object.
        let (entry, _) =
            self.create_or_open_entry(CreateOrOpenReq::named(ObjectKind::Dict, namespace, name))?;
        #[cfg(test)]
        if let Some(hook) = abandoned::AFTER_SYNC_OPEN.take() {
            hook();
        }
        if entry.meta.consistency == Consistency::Global {
            return Err(DataError::InvalidArgument(
                "SyncDictDelta cannot target a Consistency::Global Dict".into(),
            ));
        }
        self.confirm_opened(caller, &entry, Opcode::SyncDictDelta)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        let merged = if entry.meta.durable_default || self.log.is_replicated() {
            let mut gate = self.try_durable_gate(&entry)?;
            if dict.would_merge_any(&deltas) {
                self.ensure_object_logged(&entry)?;
                let mut w = BinWriter::with_capacity(64 + deltas.len() * 32);
                w.write_u8(WAL_CMD_DICT_MERGE_DELTA);
                w.write_u64(entry.meta.object_id);
                w.write_u32(deltas.len() as u32);
                for d in &deltas {
                    w.write_bytes(&d.key);
                    w.write_u8(u8::from(d.deleted));
                    w.write_u64(d.hlc_ms);
                    w.write_u32(d.logical);
                    w.write_u32(d.region_id);
                    w.write_bytes(&d.value);
                }
                let spiller = self.spiller.clone();
                self.commit_serial(&entry, &mut gate, w.as_slice(), move |body| {
                    let PrimitiveBody::Dict(dict) = body else {
                        unreachable!()
                    };
                    dict.merge_delta(deltas, &spiller)
                })??
            } else {
                0
            }
        } else {
            dict.merge_delta(deltas, &self.spiller)?
        };
        out.write_u32(merged);
        Ok(())
    }

    fn handle_sync_counter_delta(
        &self,
        caller: Caller<'_>,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        authorize_sync(caller, Opcode::SyncCounterDelta)?;

        let mut r = BinReader::new(payload);
        let namespace = r.read_string()?;
        let name = r.read_string()?;
        let _source_region_id = r.read_u32()?;
        let slot_count = r.read_checked_count(20)?;
        let mut slots = Vec::with_capacity(slot_count);
        for _ in 0..slot_count {
            let region_id = r.read_u32()?;
            let pos = r.read_u64()?;
            let neg = r.read_u64()?;
            slots.push(CounterDeltaSlot {
                region_id,
                pos,
                neg,
            });
        }
        r.finish()?;

        if name.is_empty() {
            return Err(DataError::InvalidArgument(
                "SyncCounterDelta requires a named Counter".into(),
            ));
        }

        let (entry, _) = self.create_or_open_entry(CreateOrOpenReq::named(
            ObjectKind::Counter,
            namespace,
            name,
        ))?;
        #[cfg(test)]
        if let Some(hook) = abandoned::AFTER_SYNC_OPEN.take() {
            hook();
        }
        if entry.meta.consistency == Consistency::Global {
            return Err(DataError::InvalidArgument(
                "SyncCounterDelta cannot target a Consistency::Global Counter".into(),
            ));
        }
        self.confirm_opened(caller, &entry, Opcode::SyncCounterDelta)?;
        let PrimitiveBody::Counter(ref counter) = entry.body else {
            unreachable!();
        };

        let merged_value =
            if (entry.meta.durable_default || self.log.is_replicated()) && !slots.is_empty() {
                let mut gate = self.try_durable_gate(&entry)?;
                self.ensure_object_logged(&entry)?;
                let mut w = BinWriter::with_capacity(24 + slots.len() * 20);
                w.write_u8(WAL_CMD_COUNTER_MERGE_DELTA);
                w.write_u64(entry.meta.object_id);
                w.write_u32(slots.len() as u32);
                for s in &slots {
                    w.write_u32(s.region_id);
                    w.write_u64(s.pos);
                    w.write_u64(s.neg);
                }
                self.commit_serial(&entry, &mut gate, w.as_slice(), move |body| {
                    let PrimitiveBody::Counter(counter) = body else {
                        unreachable!()
                    };
                    counter.merge_delta(&slots)
                })?
            } else {
                // Nothing to log, but the value returned must not be behind a committed add.
                if self.log.is_replicated() && !entry.pending_applies.try_drain_empty() {
                    return Err(DataError::TxConflict(
                        "object has pending durable writes; retry cross-region sync".into(),
                    ));
                }
                counter.merge_delta(&slots)
            };
        out.write_i64(merged_value);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Deterministic State Snapshot & Restore (Raft Compaction / InstallSnapshot)
    // -----------------------------------------------------------------------

    pub(crate) fn set_applied_index(&self, idx: u64) {
        let advanced = {
            let mut guard = self.applied_index.lock().unwrap_or_else(|e| e.into_inner());
            if idx > *guard {
                *guard = idx;
                true
            } else {
                false
            }
        };
        if advanced
            && self.force_sync_pending.load(Ordering::Acquire)
            && self.log.is_replicated()
            && !self.log.has_state_snapshot()
        {
            let mut st = self.resync_state.lock().unwrap_or_else(|e| e.into_inner());
            if self.force_sync_pending.load(Ordering::Acquire) {
                st.snapshotless_reset_needed = true;
            }
        }
    }

    pub(crate) fn on_leader_term_change(&self, term: LeaderTerm) {
        let entries: Vec<Arc<ObjectEntry>> = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.by_id.values().cloned().collect()
        };
        for entry in entries {
            if let PrimitiveBody::Lock(ref lock) = entry.body {
                lock.on_leader_change(term, 0);
            }
        }
    }

    /// Fast, lock-minimal estimate of the serialized byte size produced by
    /// [`Self::encode_snapshot`], used to pre-size snapshot buffers and skip compaction attempts
    /// that would exceed `DataServiceConfig::raft_max_snapshot_bytes` (clamped to
    /// `rvisor_infra_log::raft::MAX_TOTAL_SNAPSHOT_BYTES`).
    pub fn estimated_snapshot_bytes(&self) -> usize {
        let entries: Vec<Arc<ObjectEntry>> = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.by_id
                .values()
                .filter(|e| e.logged_in_wal_fast.load(Ordering::Acquire))
                .cloned()
                .collect()
        };
        let mut total = 40usize; // header(36) + crc32c trailer(4)
        for entry in &entries {
            let body_est = match &entry.body {
                PrimitiveBody::Ring(ring) => ring.estimated_snapshot_bytes(),
                PrimitiveBody::Queue(queue) => queue.estimated_snapshot_bytes(),
                PrimitiveBody::Dict(dict) => dict.estimated_snapshot_bytes(),
                PrimitiveBody::Counter(counter) => counter.estimated_snapshot_bytes(),
                PrimitiveBody::Lock(lock) => lock.estimated_snapshot_bytes(),
                PrimitiveBody::Future(fut) => fut.estimated_snapshot_bytes(),
            };
            // object_id(8) + create_params + body_len(4) + body_est + session_id(8) + expires(8)
            total = total
                .saturating_add(28)
                .saturating_add(entry.create_params.encoded_len())
                .saturating_add(body_est);
        }
        {
            let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            total = total.saturating_add(estimated_sessions_snapshot_bytes(&sessions));
        }
        total
    }

    fn check_snapshot_state(&self) -> Result<(), DataError> {
        match &self.actor_stop {
            Some(stopped) => stopped.get().map_or(Ok(()), |stop| Err(stop.error.clone())),
            None => self.log.check_state(),
        }
    }

    /// Capture a point-in-time frozen snapshot of the full durable catalog, all logged primitive
    /// bodies, and the session table with O(1) `Arc::clone` payload handles.
    ///
    /// The returned [`FrozenDataSnapshot`] is `Send + 'static` and completely detached from
    /// mutable [`DataService`] state, allowing expensive serialization, CRC32C, and disk
    /// persistence to execute off the Raft actor thread without blocking heartbeats or proposals.
    ///
    /// Note: any [`StoredValue::Spilled`] entries remain referenced by `BlobId` and rely on the
    /// backing [`BlobStore`] retaining those blobs until [`FrozenDataSnapshot::encode`] finishes
    /// (guaranteed for `DataRaftStateMachine`'s private non-GC `MemoryStore`).
    pub fn capture_frozen_snapshot(
        &self,
        last_applied_index: u64,
        last_applied_term: LeaderTerm,
    ) -> Result<FrozenDataSnapshot, DataError> {
        self.check_snapshot_state()?;
        let snap = self.capture_snapshot_state(last_applied_index, last_applied_term)?;
        self.check_snapshot_state()?;
        Ok(snap)
    }

    pub(crate) fn capture_snapshot_state(
        &self,
        last_applied_index: u64,
        last_applied_term: LeaderTerm,
    ) -> Result<FrozenDataSnapshot, DataError> {
        #[cfg(test)]
        if let Some(pause) = parked_export::BEFORE_CAPTURE_MARK.take() {
            pause();
        }
        let mark = self.apply_queues.snapshot_mark()?;
        let (next_object_id, live_entries): (u64, Vec<Arc<ObjectEntry>>) = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            let list = cat
                .by_id
                .values()
                .filter(|e| e.logged_in_wal_fast.load(Ordering::Acquire))
                .cloned()
                .collect();
            (cat.next_object_id, list)
        };

        let mut estimated_capacity = 40usize; // header(36) + crc32c(4)
        let mut entries = Vec::with_capacity(live_entries.len());
        let mut entry_marks = Vec::with_capacity(live_entries.len());
        for entry in live_entries {
            let Some(entry_mark) = entry.pending_applies.apply_mark() else {
                self.apply_queues.snapshot_mark()?;
                return Err(DataError::Timeout(
                    "snapshot deferred for an in-flight apply".into(),
                ));
            };
            let (body, body_est) = match &entry.body {
                PrimitiveBody::Ring(ring) => {
                    let frozen = ring.capture_snapshot();
                    let est = frozen.estimated_bytes();
                    (FrozenPrimitiveBody::Ring(frozen), est)
                }
                PrimitiveBody::Queue(queue) => {
                    let frozen = queue.capture_snapshot();
                    let est = frozen.estimated_bytes();
                    (FrozenPrimitiveBody::Queue(frozen), est)
                }
                PrimitiveBody::Dict(dict) => {
                    let frozen = dict.capture_snapshot();
                    let est = frozen.estimated_bytes();
                    (FrozenPrimitiveBody::Dict(frozen), est)
                }
                PrimitiveBody::Counter(counter) => {
                    let frozen = counter.capture_snapshot();
                    let est = frozen.estimated_bytes();
                    (FrozenPrimitiveBody::Counter(frozen), est)
                }
                PrimitiveBody::Lock(lock) => {
                    let frozen = lock.capture_snapshot()?;
                    let est = frozen.estimated_bytes();
                    (FrozenPrimitiveBody::Lock(frozen), est)
                }
                PrimitiveBody::Future(fut) => {
                    let frozen = fut.capture_snapshot();
                    let est = frozen.estimated_bytes();
                    (FrozenPrimitiveBody::Future(frozen), est)
                }
            };
            if entry.pending_applies.apply_mark() != Some(entry_mark) {
                if self.apply_queues.snapshot_mark()? != mark {
                    return Err(DataError::Timeout(
                        "a parked apply or a restore overlapped the snapshot capture".into(),
                    ));
                }
                return Err(DataError::Timeout(
                    "snapshot deferred for an in-flight apply".into(),
                ));
            }
            estimated_capacity = estimated_capacity
                .saturating_add(28)
                .saturating_add(entry.create_params.encoded_len())
                .saturating_add(body_est);
            entries.push(FrozenObjectEntry {
                object_id: entry.meta.object_id,
                create_params: entry.create_params.clone(),
                body,
                session_id: entry.meta.session_id,
                standalone_expires_at_ms: entry.meta.standalone_expires_at_ms.unwrap_or(0),
            });
            entry_marks.push((entry, entry_mark));
            #[cfg(test)]
            if let Some(pause) = parked_export::AFTER_CAPTURE_ENTRY.take() {
                pause();
            }
        }

        let sessions = {
            let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            estimated_capacity =
                estimated_capacity.saturating_add(estimated_sessions_snapshot_bytes(&guard));
            let sess_entries = guard.entries();
            let mut frozen_entries = Vec::with_capacity(sess_entries.len());
            let mut fenced_sessions = Vec::new();
            let mut held_locks = Vec::new();
            for s in sess_entries {
                frozen_entries.push(FrozenSessionEntry {
                    session_id: s.session_id,
                    ttl_ms: s.ttl_ms,
                    expires_at_ms: s.expires_at_ms,
                    label: s.label.clone(),
                });
                if let Some((job_id, fence)) = s.fencing {
                    fenced_sessions.push((s.session_id, job_id, fence));
                }
                for ((oid, holder_id), &token) in &s.held_locks {
                    held_locks.push((s.session_id, *oid, token, holder_id.clone()));
                }
            }
            FrozenSessions {
                next_session_id: guard.next_session_id().max(guard.local_id_ceiling()),
                entries: frozen_entries,
                fenced_sessions,
                highest_epochs: guard.highest_fences(),
                held_locks,
            }
        };

        let parked_index = self.apply_queues.parked_index.load(Ordering::Acquire);
        if self.apply_queues.snapshot_mark()? != mark {
            return Err(DataError::Timeout(
                "a parked apply or a restore overlapped the snapshot capture".into(),
            ));
        }
        for (entry, entry_mark) in &entry_marks {
            if entry.pending_applies.apply_mark() != Some(*entry_mark) {
                return Err(DataError::Timeout(
                    "snapshot deferred for an in-flight apply".into(),
                ));
            }
        }
        if last_applied_index < parked_index {
            return Err(DataError::Timeout(
                "snapshot index is behind a late commit in the image".into(),
            ));
        }
        Ok(FrozenDataSnapshot {
            last_applied_index,
            last_applied_term,
            next_object_id,
            entries,
            sessions,
            estimated_capacity,
            spiller: self.spiller.clone(),
        })
    }

    /// Serialize the full durable catalog and all logged primitive bodies into a canonical,
    /// self-contained, CRC32C-verified `RVDS` v3 snapshot suitable for Raft compaction and
    /// `InstallSnapshot` transfer.
    pub fn encode_snapshot(
        &self,
        last_applied_index: u64,
        last_applied_term: LeaderTerm,
    ) -> Result<Vec<u8>, DataError> {
        self.capture_frozen_snapshot(last_applied_index, last_applied_term)?
            .encode()
    }

    /// Replace this service's catalog and primitive state from a snapshot produced by
    /// [`Self::encode_snapshot`], returning `(last_applied_index, last_applied_term)`.
    /// Installing an older snapshot can lower job fences. Use this operator rollback only
    /// on a stopped service. Serving recovery installs the snapshot with its committed tail.
    ///
    /// For a service nothing is writing to (the state machine a Raft member applies into).
    /// It does not settle entries or fence requests: on a service that is taking writes, a
    /// request that holds an entry from before the restore writes into an object the catalog
    /// no longer has.
    pub fn restore_snapshot(&self, bytes: &[u8]) -> Result<(u64, LeaderTerm), DataError> {
        self.check_snapshot_state()?;
        let mut ready = self.fences_ready.write().unwrap_or_else(|e| e.into_inner());
        let mut recovery = self
            .local_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut applied_guard = self.applied_index.lock().unwrap_or_else(|e| e.into_inner());
        let (idx, term) = self.restore_snapshot_unlocked(bytes, recovery.as_mut())?;
        *ready = true;
        *applied_guard = idx;
        Ok((idx, term))
    }

    fn restore_snapshot_unlocked(
        &self,
        bytes: &[u8],
        recovery: Option<&mut LocalRecovery>,
    ) -> Result<(u64, LeaderTerm), DataError> {
        if bytes.len() < 40 {
            return Err(DataError::InvalidFrame(format!(
                "data snapshot truncated: {} bytes < 40",
                bytes.len()
            )));
        }
        let (payload, crc_tail) = bytes.split_at(bytes.len() - 4);
        let expected_crc = u32::from_le_bytes(crc_tail.try_into().unwrap());
        let actual_crc = crc32c(payload);
        if actual_crc != expected_crc {
            return Err(DataError::InvalidFrame(format!(
                "data snapshot CRC32C mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
            )));
        }

        let mut r = BinReader::new(payload);
        let magic = [r.read_u8()?, r.read_u8()?, r.read_u8()?, r.read_u8()?];
        if magic != DATA_SNAPSHOT_MAGIC {
            return Err(DataError::InvalidFrame(format!(
                "invalid data snapshot magic: {magic:?}"
            )));
        }
        let version = r.read_u16()?;
        if version != DATA_SNAPSHOT_VERSION {
            return Err(DataError::InvalidFrame(format!(
                "unsupported data snapshot version: {version} (expected {DATA_SNAPSHOT_VERSION})"
            )));
        }
        let reserved = r.read_u16()?;
        if reserved != 0 {
            return Err(DataError::InvalidFrame(
                "non-zero reserved bytes in data snapshot header".into(),
            ));
        }
        let last_applied_index = r.read_u64()?;
        let last_applied_term = LeaderTerm(r.read_u64()?);
        let mut next_object_id = r.read_u64()?;
        if next_object_id > REMOTE_ALIAS_ID_BASE {
            return Err(DataError::InvalidFrame(format!(
                "snapshot next_object_id ({next_object_id}) exceeds local object ID space"
            )));
        }
        let object_count = r.read_checked_count(16)?;

        let mut by_id = HashMap::with_capacity_and_hasher(object_count, FastBuildHasher::new());
        let mut by_name: HashMap<String, BTreeMap<String, u64>, FastBuildHasher> =
            HashMap::with_hasher(FastBuildHasher::new());
        let mut new_leader_reaper: ReaperMap = HashMap::with_hasher(FastBuildHasher::new());
        let mut new_standalone_reaper = BTreeSet::new();
        let mut any_durable_default = false;

        for _ in 0..object_count {
            let object_id = r.read_u64()?;
            if object_id >= REMOTE_ALIAS_ID_BASE {
                return Err(DataError::InvalidFrame(format!(
                    "snapshot object_id ({object_id}) is in reserved remote alias space"
                )));
            }
            let req = CreateOrOpenReq::decode(&mut r)?;
            let body_bytes = r.read_bytes_slice()?;

            if object_id >= next_object_id {
                next_object_id = object_id.saturating_add(1);
            }

            let body = build_primitive_body(&req, self.cfg.region_id, 0, 0)?;
            match &body {
                PrimitiveBody::Ring(ring) => {
                    let mut br = BinReader::new(body_bytes);
                    ring.restore_snapshot(&self.spiller, &mut br)?;
                    br.finish()?;
                }
                PrimitiveBody::Queue(queue) => {
                    let mut br = BinReader::new(body_bytes);
                    queue.restore_snapshot(&self.spiller, &mut br, self.clock.now_ms())?;
                    br.finish()?;
                }
                PrimitiveBody::Dict(dict) => {
                    let mut br = BinReader::new(body_bytes);
                    dict.restore_snapshot(&self.spiller, &mut br)?;
                    br.finish()?;
                }
                PrimitiveBody::Counter(counter) => {
                    let mut br = BinReader::new(body_bytes);
                    counter.restore_snapshot(&mut br)?;
                    br.finish()?;
                }
                PrimitiveBody::Lock(lock) => {
                    lock.restore_snapshot(body_bytes)?;
                }
                PrimitiveBody::Future(fut) => {
                    let mut br = BinReader::new(body_bytes);
                    fut.restore_snapshot(&self.spiller, &mut br)?;
                    br.finish()?;
                }
            }
            let sid = r.read_u64()?;
            let exp = r.read_u64()?;
            let (session_id, standalone_expires_at_ms) = (sid, (exp != 0).then_some(exp));

            let ephemeral = req.name.is_empty();
            let durable_default = req.durable_default || req.kind.always_durable();
            if durable_default {
                any_durable_default = true;
            }
            let meta = ObjectMeta {
                object_id,
                kind: req.kind,
                reserved_namespace: is_reserved_namespace(&req.namespace),
                namespace: req.namespace.clone(),
                name: req.name.clone(),
                ephemeral,
                session_id,
                standalone_expires_at_ms,
                consistency: req.consistency,
                durable_default,
                home_region: if req.home_region.is_empty() {
                    self.cfg.region_name.clone()
                } else {
                    req.home_region.clone()
                },
                remote_object_id: None,
            };
            let entry = ObjectEntry::registered(
                &self.apply_queues,
                meta,
                req.clone(),
                true,
                self.current_entry_term(),
                body,
            );
            if !ephemeral {
                if let Some(ns_map) = by_name.get_mut(&req.namespace) {
                    ns_map.insert(req.name, object_id);
                } else {
                    let mut ns_map = BTreeMap::new();
                    ns_map.insert(req.name, object_id);
                    by_name.insert(req.namespace, ns_map);
                }
            }
            if let Some(exp) = entry.meta.standalone_expires_at_ms {
                new_standalone_reaper.insert((exp, object_id, entry.reaper_key));
            }
            if entry.needs_leader_tick() {
                entry
                    .reaper_state
                    .store(REAPER_REGISTERED, Ordering::Release);
                new_leader_reaper.insert(entry.reaper_key, Arc::downgrade(&entry));
            }
            by_id.insert(object_id, entry);
        }

        let mut sessions = SessionTable::new();
        sessions.raise_next_session_id(r.read_u64()?);
        let count = r.read_checked_count(28)?;
        for _ in 0..count {
            let session_id = r.read_u64()?;
            let ttl_ms = r.read_u64()?;
            let expires_at_ms = r.read_u64()?;
            let label = r.read_string()?;
            sessions.insert(session_id, ttl_ms, expires_at_ms, label);
        }
        for e in by_id.values().filter(|e| e.meta.session_id != 0) {
            let _ = sessions.attach_ephemeral(e.meta.session_id, e.meta.object_id, 0);
        }
        // Trailing fencing & epoch table (omitted when all three tables are empty).
        if r.remaining() > 0 {
            let fenced_count = r.read_checked_count(34)?;
            for _ in 0..fenced_count {
                let sid = r.read_u64()?;
                let job_id = JobId::new(r.read_u16()?, r.read_u64()?);
                let fence = JobFence {
                    incarnation: r.read_u64()?,
                    epoch: r.read_u64()?,
                };
                sessions.set_session_fencing(sid, job_id, fence);
            }
            let fence_count = r.read_checked_count(26)?;
            for _ in 0..fence_count {
                let job_id = JobId::new(r.read_u16()?, r.read_u64()?);
                let fence = JobFence {
                    incarnation: r.read_u64()?,
                    epoch: r.read_u64()?,
                };
                sessions.raise_fence(job_id, fence, 0);
            }
            let lock_count = r.read_checked_count(28)?;
            for _ in 0..lock_count {
                let sid = r.read_u64()?;
                let oid = r.read_u64()?;
                let token = r.read_u64()?;
                let holder_id = r.read_string()?;
                let _ = sessions.attach_lock(sid, oid, holder_id, token);
            }
        }
        r.finish()?;
        self.check_snapshot_state()?;

        let cells = self.grant_fences.lock().unwrap_or_else(|e| e.into_inner());
        let orders: Vec<_> = cells
            .values()
            .map(|cell| cell.order.write().unwrap_or_else(|e| e.into_inner()))
            .collect();
        let old_entries: Vec<Arc<ObjectEntry>> = {
            let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
            let old: Vec<_> = std::mem::replace(&mut cat.by_id, by_id)
                .into_values()
                .collect();
            cat.by_name = by_name;
            cat.next_object_id = next_object_id.max(1);
            {
                let mut cur_sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                let floor = self
                    .min_next_session_id
                    .load(Ordering::Acquire)
                    .max(cur_sessions.next_session_id());
                sessions.raise_next_session_id(floor);
                self.record_next_session_id_floor(sessions.next_session_id());
                *cur_sessions = sessions;
            }
            for cell in cells.values() {
                cell.moved();
            }
            self.reaper
                .replace_all(&old, new_leader_reaper, new_standalone_reaper);
            old
        };
        drop(orders);
        drop(cells);
        self.any_durable_default
            .store(any_durable_default, Ordering::Release);
        for old in old_entries {
            old.close_and_wake();
        }

        if let Some(base) = recovery {
            base.replayed_through = last_applied_index;
            base.unattached.clear();
        }
        self.apply_queues.image_replaced();
        Ok((last_applied_index, last_applied_term))
    }

    fn reset_serving_state_unlocked(&self, recovery: Option<&mut LocalRecovery>) {
        let cells = self.grant_fences.lock().unwrap_or_else(|e| e.into_inner());
        let orders: Vec<_> = cells
            .values()
            .map(|cell| cell.order.write().unwrap_or_else(|e| e.into_inner()))
            .collect();
        let old_entries: Vec<Arc<ObjectEntry>> = {
            let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
            let old: Vec<_> = std::mem::take(&mut cat.by_id).into_values().collect();
            cat.by_name.clear();
            cat.next_object_id = 1;
            {
                let mut cur_sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                let floor = self
                    .min_next_session_id
                    .load(Ordering::Acquire)
                    .max(cur_sessions.next_session_id());
                let mut fresh_sessions = SessionTable::new();
                fresh_sessions.raise_next_session_id(floor);
                self.record_next_session_id_floor(fresh_sessions.next_session_id());
                *cur_sessions = fresh_sessions;
            }
            for cell in cells.values() {
                cell.moved();
            }
            self.reaper.replace_all(
                &old,
                HashMap::with_hasher(FastBuildHasher::new()),
                BTreeSet::new(),
            );
            old
        };
        drop(orders);
        drop(cells);
        self.any_durable_default.store(false, Ordering::Release);
        for old in old_entries {
            old.close_and_wake();
        }
        if let Some(base) = recovery {
            base.replayed_through = 0;
            base.unattached.clear();
        }
        self.apply_queues.image_replaced();
    }

    // -----------------------------------------------------------------------
    // Deterministic WAL Command Replay (Startup Recovery + Follower Apply)
    // -----------------------------------------------------------------------

    pub(crate) fn apply_wal_command(
        &self,
        bytes: &[u8],
        new_term: Option<LeaderTerm>,
        replay_mode: SessionReplayMode<'_>,
    ) -> Result<(), WalApplyError> {
        self.apply_wal_command_at(0, bytes, new_term, replay_mode)
    }

    pub(crate) fn apply_wal_command_at(
        &self,
        index: u64,
        bytes: &[u8],
        new_term: Option<LeaderTerm>,
        replay_mode: SessionReplayMode<'_>,
    ) -> Result<(), WalApplyError> {
        let mut r = BinReader::new(bytes);
        let mut cmd = r.read_u8()?;
        let mut expired = Vec::new();
        if cmd == WAL_CMD_QUEUE_WITH_EXPIRY {
            let count = r.read_checked_count(8)?;
            expired.reserve(count);
            for _ in 0..count {
                expired.push(r.read_u64()?);
            }
            cmd = r.read_u8()?;
            if !matches!(cmd, WAL_CMD_QUEUE_PUT_V2 | WAL_CMD_QUEUE_ACK_SEQS) {
                return Err(WalApplyError::Decode(DataError::InvalidFrame(
                    "expected put or removal in queue expiry record".into(),
                )));
            }
        }
        let header = r;
        apply_or_abort(
            || {
                let mut header = header;
                let kind = if matches!(
                    cmd,
                    WAL_CMD_SESSION_OPEN
                        | WAL_CMD_SESSION_CLOSE
                        | WAL_CMD_SESSION_OPEN_FENCED
                        | WAL_CMD_SESSION_HEARTBEAT
                        | WAL_CMD_SESSION_ID_FLOOR
                ) {
                    "session"
                } else {
                    "object"
                };
                format!(
                    "{kind} {} (replaying WAL command {cmd})",
                    header.read_u64().unwrap_or_default()
                )
            },
            || self.apply_wal_body(index, cmd, r, &expired, new_term, replay_mode),
        )
    }

    fn apply_wal_body(
        &self,
        index: u64,
        cmd: u8,
        mut r: BinReader<'_>,
        expired: &[u64],
        new_term: Option<LeaderTerm>,
        replay_mode: SessionReplayMode<'_>,
    ) -> Result<(), WalApplyError> {
        let finish = |r: BinReader<'_>| {
            r.finish()?;
            if let Some(term) = new_term {
                self.on_leader_term_change(term);
            }
            Ok::<(), DataError>(())
        };
        match cmd {
            WAL_CMD_CREATE_OBJECT => {
                let object_id = r.read_u64()?;
                let req = CreateOrOpenReq::decode(&mut r)?;
                let read_token = r.read_u128()?;
                let write_token = r.read_u128()?;
                let standalone_expires_at_ms = if r.remaining() == 0 {
                    None
                } else {
                    Some(r.read_u64()?)
                };
                finish(r)?;
                if object_id >= REMOTE_ALIAS_ID_BASE {
                    return Err(WalApplyError::Rejected(DataError::InvalidArgument(
                        format!("object ID {object_id} is in reserved remote alias space"),
                    )));
                }
                let Some(next_object_id) = object_id.checked_add(1) else {
                    return Err(WalApplyError::Rejected(DataError::InvalidArgument(
                        "object ID has no successor".into(),
                    )));
                };

                let body = build_primitive_body(&req, self.cfg.region_id, read_token, write_token)
                    .map_err(WalApplyError::Rejected)?;
                let ephemeral = req.name.is_empty();
                let session_id = if ephemeral { req.session_id } else { 0 };
                let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
                cat.next_object_id = cat.next_object_id.max(next_object_id);
                let replacing_provisional = match cat.by_id.get(&object_id) {
                    Some(existing) if existing.logged_in_wal_fast.load(Ordering::Acquire) => {
                        return Ok(());
                    }
                    Some(_) => true,
                    None => false,
                };
                if session_id != 0
                    && let Err(err) = self
                        .sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .attach_ephemeral(session_id, object_id, 0)
                {
                    match replay_mode {
                        SessionReplayMode::Strict => {
                            return Err(WalApplyError::Rejected(err));
                        }
                        SessionReplayMode::LocalTrackUnattached(unattached) => {
                            unattached.insert(object_id);
                        }
                        SessionReplayMode::LocalCompactedPrefix => {}
                    }
                }
                let evicted_provisional = if replacing_provisional {
                    let prev = cat.by_id.remove(&object_id).expect("checked above");
                    if !prev.meta.ephemeral
                        && cat.get_by_name(&prev.meta.namespace, &prev.meta.name) == Some(object_id)
                    {
                        cat.remove_by_name(&prev.meta.namespace, &prev.meta.name);
                    }
                    if prev.meta.ephemeral
                        && prev.meta.session_id != 0
                        && prev.meta.session_id != session_id
                    {
                        self.sessions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .detach_ephemeral(prev.meta.session_id, object_id);
                    }
                    self.reaper.retire(&prev);
                    Some(prev)
                } else {
                    None
                };
                let durable_default = req.durable_default || req.kind.always_durable();
                if durable_default {
                    self.any_durable_default.store(true, Ordering::Relaxed);
                }
                let meta = ObjectMeta {
                    object_id,
                    kind: req.kind,
                    reserved_namespace: is_reserved_namespace(&req.namespace),
                    namespace: req.namespace.clone(),
                    name: req.name.clone(),
                    ephemeral,
                    session_id,
                    standalone_expires_at_ms,
                    consistency: req.consistency,
                    durable_default,
                    home_region: if req.home_region.is_empty() {
                        self.cfg.region_name.clone()
                    } else {
                        req.home_region.clone()
                    },
                    remote_object_id: None,
                };
                let entry = ObjectEntry::registered(
                    &self.apply_queues,
                    meta,
                    req.clone(),
                    true,
                    self.current_entry_term(),
                    body,
                );
                self.reaper.register_standalone(&entry);
                cat.by_id.insert(object_id, entry);
                if !ephemeral {
                    cat.insert_by_name(&req.namespace, req.name, object_id);
                }
                drop(cat);
                if let Some(prev) = evicted_provisional {
                    prev.retire_resynced();
                    prev.close_and_wake();
                }
            }
            WAL_CMD_SESSION_OPEN => {
                let session_id = r.read_u64()?;
                let ttl_ms = r.read_u64()?;
                let expires_at_ms = r.read_u64()?;
                let label = r.read_string()?;
                finish(r)?;
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(session_id, ttl_ms, expires_at_ms, label);
                self.record_next_session_id_floor(session_id.saturating_add(1));
            }
            WAL_CMD_SESSION_HEARTBEAT => {
                let session_id = r.read_u64()?;
                let ttl_ms = r.read_u64()?;
                let expires_at_ms = r.read_u64()?;
                finish(r)?;
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .set_expiry(session_id, ttl_ms, expires_at_ms);
            }
            WAL_CMD_SESSION_CLOSE => {
                let session_id = r.read_u64()?;
                finish(r)?;
                self.remove_session_objects(session_id);
            }
            WAL_CMD_SESSION_OPEN_FENCED => {
                let session_id = r.read_u64()?;
                let ttl_ms = r.read_u64()?;
                let expires_at_ms = r.read_u64()?;
                let job_shard = r.read_u16()?;
                let job_seq = r.read_u64()?;
                let fence = JobFence {
                    incarnation: r.read_u64()?,
                    epoch: r.read_u64()?,
                };
                let now_ms = r.read_u64()?;
                finish(r)?;
                let cell = self.fence_cell(JobId::new(job_shard, job_seq));
                let _order = cell.order.write().unwrap_or_else(|e| e.into_inner());
                self.apply_session_open_fenced(
                    session_id,
                    ttl_ms,
                    expires_at_ms,
                    (JobId::new(job_shard, job_seq), fence, &cell),
                    index,
                    now_ms,
                );
            }
            WAL_CMD_FENCE_RAISE => {
                let job_id = JobId::new(r.read_u16()?, r.read_u64()?);
                let fence = JobFence {
                    incarnation: r.read_u64()?,
                    epoch: r.read_u64()?,
                };
                let now_ms = r.read_u64()?;
                finish(r)?;
                let cell = self.fence_cell(job_id);
                let _order = cell.order.write().unwrap_or_else(|e| e.into_inner());
                self.apply_fence_raise(&cell, job_id, fence, index, now_ms);
            }
            WAL_CMD_SESSION_ID_FLOOR => {
                let floor = r.read_u64()?;
                if floor == 0 {
                    return Err(WalApplyError::Decode(DataError::InvalidFrame(
                        "session ID floor must be >= 1".into(),
                    )));
                }
                finish(r)?;
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .raise_next_session_id(floor);
                self.record_next_session_id_floor(floor);
            }
            WAL_CMD_DELETE_OBJECT => {
                let object_id = r.read_u64()?;
                finish(r)?;
                if let SessionReplayMode::LocalTrackUnattached(unattached) = replay_mode {
                    unattached.remove(&object_id);
                }
                let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
                let Some(entry) = cat.by_id.remove(&object_id) else {
                    return Ok(());
                };
                if !entry.meta.ephemeral
                    && cat.get_by_name(&entry.meta.namespace, &entry.meta.name) == Some(object_id)
                {
                    cat.remove_by_name(&entry.meta.namespace, &entry.meta.name);
                } else if entry.meta.ephemeral && entry.meta.session_id != 0 {
                    self.sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .detach_ephemeral(entry.meta.session_id, object_id);
                }
                drop(cat);
                self.reaper.retire(&entry);
                entry.close_and_wake();
                entry.retire_deleted();
            }
            WAL_CMD_RING_APPEND => {
                let object_id = r.read_u64()?;
                let count = r.read_checked_count(5)?;
                let mut parsed = Vec::with_capacity(count);
                for _ in 0..count {
                    parsed.push(ParsedWalValue::decode(&mut r)?);
                }
                finish(r)?;
                let mut items = Vec::with_capacity(count);
                for val in parsed {
                    items.push(
                        self.spiller
                            .materialize_wal_value(val)
                            .map_err(WalApplyError::Storage)?,
                    );
                }
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Ring(ref ring) = entry.body
                {
                    ring.append_batch(items);
                }
            }
            WAL_CMD_RING_APPEND_INLINE => {
                let object_id = r.read_u64()?;
                let count = r.read_checked_count(4)?;
                let mut items = Vec::with_capacity(count);
                if count == 0 {
                    finish(r)?;
                } else if count == 1 {
                    let bytes = r.read_bytes_slice()?;
                    finish(r)?;
                    items.push(
                        self.spiller
                            .store_slice(bytes)
                            .map_err(WalApplyError::Storage)?,
                    );
                } else {
                    let threshold = self.spiller.threshold();
                    let mut slices = Vec::with_capacity(count);
                    let mut total_bytes = 0usize;
                    let mut all_inline = true;
                    for _ in 0..count {
                        let bytes = r.read_bytes_slice()?;
                        if bytes.len() > threshold {
                            all_inline = false;
                        }
                        total_bytes = total_bytes.saturating_add(bytes.len());
                        slices.push(bytes);
                    }
                    finish(r)?;
                    if all_inline && total_bytes <= u32::MAX as usize {
                        let mut packed = Vec::with_capacity(total_bytes);
                        let mut spans = Vec::with_capacity(count);
                        for s in slices {
                            let start = packed.len() as u32;
                            packed.extend_from_slice(s);
                            spans.push((start, s.len() as u32));
                        }
                        let arc = Arc::new(packed);
                        for (start, len) in spans {
                            items.push(StoredValue::SharedSlice {
                                buf: Arc::clone(&arc),
                                start,
                                len,
                            });
                        }
                    } else {
                        for s in slices {
                            items.push(
                                self.spiller
                                    .store_slice(s)
                                    .map_err(WalApplyError::Storage)?,
                            );
                        }
                    }
                }
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Ring(ref ring) = entry.body
                {
                    ring.append_batch(items);
                }
            }
            WAL_CMD_QUEUE_PUT_V2 => {
                let object_id = r.read_u64()?;
                let first_seq = r.read_u64()?;
                let expire_at_ms = r.read_u64()?;
                let count = r.read_checked_count(5)?;
                let mut parsed = Vec::with_capacity(count);
                for _ in 0..count {
                    parsed.push(ParsedWalValue::decode(&mut r)?);
                }
                finish(r)?;
                if first_seq.checked_add(count as u64).is_none() {
                    return Err(WalApplyError::Rejected(DataError::InvalidArgument(
                        "queue sequence range overflows".into(),
                    )));
                }
                let mut items = Vec::with_capacity(count);
                for val in parsed {
                    items.push(
                        self.spiller
                            .materialize_wal_value(val)
                            .map_err(WalApplyError::Storage)?,
                    );
                }
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Queue(ref q) = entry.body
                {
                    let had_items = !items.is_empty();
                    q.replay_put_with_expiry(
                        first_seq,
                        expire_at_ms,
                        items,
                        self.clock.now_ms(),
                        expired,
                    );
                    if expire_at_ms > 0 && had_items {
                        self.reaper.register_leader(&entry);
                    }
                }
            }
            WAL_CMD_QUEUE_EXPIRE_SEQS => {
                let object_id = r.read_u64()?;
                let count = r.read_checked_count(8)?;
                let mut seqs = Vec::with_capacity(count);
                for _ in 0..count {
                    seqs.push(r.read_u64()?);
                }
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Queue(ref q) = entry.body
                {
                    q.replay_expire_seqs(&seqs);
                    if entry.reaper_registered() && !q.needs_tick() {
                        self.reaper.unregister_leader_if_idle(&entry);
                    }
                }
            }
            WAL_CMD_QUEUE_ACK_SEQS => {
                let object_id = r.read_u64()?;
                let count = r.read_checked_count(8)?;
                let mut seqs = Vec::with_capacity(count);
                for _ in 0..count {
                    seqs.push(r.read_u64()?);
                }
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Queue(ref q) = entry.body
                {
                    q.replay_ack_with_expiry(&seqs, expired);
                    if entry.reaper_registered() && !q.needs_tick() {
                        self.reaper.unregister_leader_if_idle(&entry);
                    }
                }
            }
            WAL_CMD_DICT_PUT => {
                let object_id = r.read_u64()?;
                let now_ms = r.read_u64()?;
                let count = r.read_checked_count(9)?;
                let mut parsed = Vec::with_capacity(count);
                for _ in 0..count {
                    let k = r.read_bytes_slice()?;
                    let v = ParsedWalValue::decode(&mut r)?;
                    parsed.push((k, v));
                }
                finish(r)?;
                let mut pairs = Vec::with_capacity(count);
                for (k, v) in parsed {
                    pairs.push((
                        k.to_vec(),
                        self.spiller
                            .materialize_wal_value(v)
                            .map_err(WalApplyError::Storage)?,
                    ));
                }
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Dict(ref d) = entry.body
                {
                    d.put_batch(pairs, now_ms);
                }
            }
            WAL_CMD_DICT_DELETE => {
                let object_id = r.read_u64()?;
                let now_ms = r.read_u64()?;
                let count = r.read_checked_count(4)?;
                let mut keys = Vec::with_capacity(count);
                for _ in 0..count {
                    keys.push(r.read_bytes_vec()?);
                }
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Dict(ref d) = entry.body
                {
                    d.delete_batch(&keys, now_ms);
                }
            }
            WAL_CMD_DICT_CLEAR => {
                let object_id = r.read_u64()?;
                let now_ms = r.read_u64()?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Dict(ref d) = entry.body
                {
                    d.clear(now_ms);
                }
            }
            WAL_CMD_DICT_MERGE_DELTA => {
                let object_id = r.read_u64()?;
                let count = r.read_checked_count(25)?;
                let mut deltas = Vec::with_capacity(count);
                for _ in 0..count {
                    let key = r.read_bytes_vec()?;
                    let deleted = r.read_bool_u8("deleted")?;
                    let hlc_ms = r.read_u64()?;
                    let logical = r.read_u32()?;
                    let region_id = r.read_u32()?;
                    let value = r.read_bytes_vec()?;
                    deltas.push(DictDeltaEntry {
                        key,
                        deleted,
                        hlc_ms,
                        logical,
                        region_id,
                        value,
                    });
                }
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Dict(ref d) = entry.body
                {
                    d.merge_delta(deltas, &self.spiller)
                        .map_err(WalApplyError::Storage)?;
                }
            }
            WAL_CMD_DICT_TX => {
                enum ParsedDictTxOp<'a> {
                    Put(&'a [u8], ParsedWalValue<'a>),
                    Delete(&'a [u8]),
                }
                let object_id = r.read_u64()?;
                let now_ms = r.read_u64()?;
                let count = r.read_checked_count(5)?;
                let mut parsed = Vec::with_capacity(count);
                for _ in 0..count {
                    let op = r.read_u8()?;
                    let k = r.read_bytes_slice()?;
                    match op {
                        1 => {
                            let v = ParsedWalValue::decode(&mut r)?;
                            parsed.push(ParsedDictTxOp::Put(k, v));
                        }
                        2 => parsed.push(ParsedDictTxOp::Delete(k)),
                        other => {
                            return Err(DataError::InvalidFrame(format!(
                                "invalid WAL_CMD_DICT_TX op {other}"
                            ))
                            .into());
                        }
                    }
                }
                finish(r)?;
                let mut ops = Vec::with_capacity(count);
                for op in parsed {
                    match op {
                        ParsedDictTxOp::Put(k, v) => {
                            let v = self
                                .spiller
                                .materialize_wal_value(v)
                                .map_err(WalApplyError::Storage)?;
                            ops.push(PreparedDictTxWrite::Put(k.to_vec(), v));
                        }
                        ParsedDictTxOp::Delete(k) => {
                            ops.push(PreparedDictTxWrite::Delete(k.to_vec()));
                        }
                    }
                }
                // Apply atomically with a SINGLE version bump!
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Dict(ref d) = entry.body
                {
                    d.apply_prepared_tx(ops, now_ms);
                }
            }
            WAL_CMD_COUNTER_SET => {
                let object_id = r.read_u64()?;
                let value = r.read_i64()?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Counter(ref c) = entry.body
                {
                    let _ = c.set(value);
                }
            }
            WAL_CMD_COUNTER_ADD => {
                let object_id = r.read_u64()?;
                let delta = r.read_i64()?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Counter(ref c) = entry.body
                {
                    let _ = c.add(delta);
                }
            }
            WAL_CMD_COUNTER_MERGE_DELTA => {
                let object_id = r.read_u64()?;
                let count = r.read_checked_count(20)?;
                let mut slots = Vec::with_capacity(count);
                for _ in 0..count {
                    let region_id = r.read_u32()?;
                    let pos = r.read_u64()?;
                    let neg = r.read_u64()?;
                    slots.push(CounterDeltaSlot {
                        region_id,
                        pos,
                        neg,
                    });
                }
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Counter(ref c) = entry.body
                {
                    c.merge_delta(&slots);
                }
            }
            WAL_CMD_LOCK_GRANT => {
                let object_id = r.read_u64()?;
                let holder_id = r.read_str_slice()?;
                let mode_raw = r.read_u8()?;
                let mode = LockMode::from_u8(mode_raw).ok_or_else(|| {
                    DataError::InvalidFrame(format!("invalid WAL lock mode {mode_raw}"))
                })?;
                let ttl_ms = r.read_u64()?;
                let now_ms = r.read_u64()?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Lock(ref l) = entry.body
                {
                    let holder_session_id = parse_session_holder_id(holder_id);
                    if let Some(sid) = holder_session_id
                        && matches!(replay_mode, SessionReplayMode::Strict)
                    {
                        self.sessions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .validate_active_session(sid, 0)
                            .map_err(WalApplyError::Rejected)?;
                    }
                    if let Ok(resp) = l.replay_grant(holder_id, mode, ttl_ms, now_ms) {
                        self.reaper.register_leader(&entry);
                        if let Some(sid) = holder_session_id {
                            let _ = self
                                .sessions
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .attach_lock(
                                    sid,
                                    object_id,
                                    holder_id.to_owned(),
                                    resp.fencing_token,
                                );
                        }
                    }
                }
            }
            WAL_CMD_LOCK_RENEW => {
                let object_id = r.read_u64()?;
                let holder_id = r.read_str_slice()?;
                let fencing_token = r.read_u64()?;
                let ttl_ms = r.read_u64()?;
                let now_ms = r.read_u64()?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Lock(ref l) = entry.body
                    && l.replay_renew(holder_id, fencing_token, ttl_ms, now_ms)
                        .is_ok()
                {
                    self.reaper.register_leader(&entry);
                }
            }
            WAL_CMD_LOCK_RELEASE => {
                let object_id = r.read_u64()?;
                let holder_id = r.read_str_slice()?;
                let fencing_token = r.read_u64()?;
                let now_ms = r.read_u64()?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Lock(ref l) = entry.body
                {
                    if let Ok(0) = l.replay_release(holder_id, fencing_token, now_ms)
                        && let Some(sid) = parse_session_holder_id(holder_id)
                    {
                        self.sessions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .detach_lock(sid, object_id, holder_id);
                    }
                    if entry.reaper_registered() && !l.needs_tick() {
                        self.reaper.unregister_leader_if_idle(&entry);
                    }
                }
            }
            WAL_CMD_FUTURE_RESOLVE => {
                let object_id = r.read_u64()?;
                let resolved_at_ms = r.read_u64()?;
                let is_error = r.read_bool_u8("is_error")?;
                let error_code = r.read_u32()?;
                let parsed = ParsedWalValue::decode(&mut r)?;
                finish(r)?;
                let payload = self
                    .spiller
                    .materialize_wal_value(parsed)
                    .map_err(WalApplyError::Storage)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Future(ref f) = entry.body
                {
                    f.replay_resolve(resolved_at_ms, is_error, error_code, payload);
                }
            }
            WAL_CMD_FUTURE_SUBSCRIBE => {
                let object_id = r.read_u64()?;
                let subscriber_id = r.read_string()?;
                let delivery_id = r.read_u64()?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Future(ref f) = entry.body
                {
                    f.replay_subscriber(subscriber_id, delivery_id)
                        .map_err(WalApplyError::Rejected)?;
                }
            }
            WAL_CMD_FUTURE_ACK => {
                let object_id = r.read_u64()?;
                let delivery_id = r.read_u64()?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Future(ref f) = entry.body
                {
                    f.ack_notification(delivery_id);
                }
            }
            other => {
                return Err(
                    DataError::InvalidFrame(format!("unknown WAL command tag {other}")).into(),
                );
            }
        }
        Ok(())
    }
}

struct StreamCancelGuard<'a> {
    svc: &'a DataService,
    conn_id: u64,
    stream_id: u64,
    flag: Arc<AtomicBool>,
}

impl Drop for StreamCancelGuard<'_> {
    fn drop(&mut self) {
        let mut map = self
            .svc
            .inflight_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.remove(&(self.conn_id, self.stream_id));
    }
}

fn build_primitive_body(
    req: &CreateOrOpenReq,
    region_id: u32,
    read_token: u128,
    write_token: u128,
) -> Result<PrimitiveBody, DataError> {
    match req.kind {
        ObjectKind::Ring => Ok(PrimitiveBody::Ring(RingObject::new(
            req.capacity,
            req.max_bytes,
        ))),
        ObjectKind::Queue => {
            let single_reader = (req.obj_flags & OBJ_FLAG_SINGLE_READER) != 0;
            Ok(PrimitiveBody::Queue(Box::new(QueueObject::new(
                single_reader,
                req.ttl_ms,
                req.capacity,
            ))))
        }
        ObjectKind::Dict => Ok(PrimitiveBody::Dict(DictObject::new(
            req.consistency,
            region_id,
        ))),
        ObjectKind::Counter => Ok(PrimitiveBody::Counter(CounterObject::new(
            req.consistency,
            region_id,
            req.min_val,
            req.max_val,
        )?)),
        ObjectKind::Lock | ObjectKind::RLock | ObjectKind::RWLock => {
            Ok(PrimitiveBody::Lock(LockObject::new(req.kind, req.ttl_ms)))
        }
        ObjectKind::Future => Ok(PrimitiveBody::Future(FutureObject::new(
            read_token,
            write_token,
        ))),
    }
}

fn encode_wal_create_object(
    w: &mut BinWriter,
    object_id: u64,
    req: &CreateOrOpenReq,
    read_token: u128,
    write_token: u128,
    standalone_expires_at_ms: Option<u64>,
) {
    w.write_u8(WAL_CMD_CREATE_OBJECT);
    w.write_u64(object_id);
    req.encode(w);
    w.write_u128(read_token);
    w.write_u128(write_token);
    // Optional trailing field, so records written before it existed still decode.
    if let Some(exp) = standalone_expires_at_ms {
        w.write_u64(exp);
    }
}

#[inline]
const fn is_replicated_mutating_opcode(opcode: Opcode) -> bool {
    matches!(
        opcode,
        Opcode::OpenSession
            | Opcode::SessionOpenFenced
            | Opcode::HeartbeatSession
            | Opcode::CloseSession
            | Opcode::CreateOrOpenObject
            | Opcode::DeleteObject
            | Opcode::RingAppend
            | Opcode::QueuePut
            | Opcode::QueueGet
            | Opcode::QueueAck
            | Opcode::QueueNack
            | Opcode::DictPut
            | Opcode::DictDelete
            | Opcode::SyncDictDelta
            | Opcode::SyncCounterDelta
            | Opcode::DictCas
            | Opcode::DictTx
            | Opcode::DictClear
            | Opcode::CounterAdd
            | Opcode::CounterSet
            | Opcode::CounterCas
            | Opcode::LockAcquire
            | Opcode::LockRelease
            | Opcode::LockRenew
            | Opcode::FutureResolve
            | Opcode::FutureSubscribe
            | Opcode::FutureAckNotification
    )
}

#[inline]
const fn is_replicated_read_opcode(opcode: Opcode) -> bool {
    matches!(
        opcode,
        Opcode::ListObjects
            | Opcode::OpenObject
            | Opcode::ObjectScan
            | Opcode::RingFetch
            | Opcode::RingSeek
            | Opcode::RingStats
            | Opcode::QueueStats
            | Opcode::QueuePeek
            | Opcode::DictGet
            | Opcode::DictKeys
            | Opcode::DictScan
            | Opcode::DictLen
            | Opcode::CounterGet
            | Opcode::LockCheck
            | Opcode::FutureAwait
    )
}

enum FrozenPrimitiveBody {
    Ring(FrozenRing),
    Queue(FrozenQueue),
    Dict(FrozenDict),
    Counter(FrozenCounter),
    Lock(FrozenLock),
    Future(FrozenFuture),
}

struct FrozenObjectEntry {
    object_id: u64,
    create_params: CreateOrOpenReq,
    body: FrozenPrimitiveBody,
    session_id: u64,
    standalone_expires_at_ms: u64,
}

struct FrozenSessionEntry {
    session_id: u64,
    ttl_ms: u64,
    expires_at_ms: u64,
    label: String,
}

struct FrozenSessions {
    next_session_id: u64,
    entries: Vec<FrozenSessionEntry>,
    fenced_sessions: Vec<(u64, JobId, JobFence)>,
    highest_epochs: Vec<(JobId, JobFence)>,
    held_locks: Vec<(u64, u64, u64, String)>,
}

/// Point-in-time frozen snapshot of [`DataService`] state captured with O(1) `Arc::clone`
/// payload handles so expensive encoding, CRC32C, and disk persistence can run off the
/// Raft actor thread without blocking heartbeats or proposals.
pub struct FrozenDataSnapshot {
    last_applied_index: u64,
    last_applied_term: LeaderTerm,
    next_object_id: u64,
    entries: Vec<FrozenObjectEntry>,
    sessions: FrozenSessions,
    estimated_capacity: usize,
    spiller: BlobSpiller,
}

impl FrozenDataSnapshot {
    /// Encode this point-in-time frozen snapshot into the canonical `RVDS` v3 binary format
    /// with trailing CRC32C checksum.
    pub fn encode(mut self) -> Result<Vec<u8>, DataError> {
        self.entries.sort_unstable_by_key(|e| e.object_id);

        let mut w = BinWriter::with_capacity(self.estimated_capacity);
        w.write_raw(&DATA_SNAPSHOT_MAGIC);
        w.write_u16(DATA_SNAPSHOT_VERSION);
        w.write_u16(0); // reserved
        w.write_u64(self.last_applied_index);
        w.write_u64(self.last_applied_term.0);
        w.write_u64(self.next_object_id);
        w.write_u32(self.entries.len() as u32);

        for entry in self.entries {
            w.write_u64(entry.object_id);
            entry.create_params.encode(&mut w);
            let len_pos = w.len();
            w.write_u32(0); // patched with body length below
            let body_start = w.len();
            match entry.body {
                FrozenPrimitiveBody::Ring(ring) => ring.encode(&self.spiller, &mut w)?,
                FrozenPrimitiveBody::Queue(queue) => queue.encode(&self.spiller, &mut w)?,
                FrozenPrimitiveBody::Dict(dict) => dict.encode(&self.spiller, &mut w)?,
                FrozenPrimitiveBody::Counter(counter) => counter.encode(&mut w),
                FrozenPrimitiveBody::Lock(lock) => lock.encode(&mut w),
                FrozenPrimitiveBody::Future(fut) => fut.encode(&self.spiller, &mut w)?,
            }
            let body_len = u32::try_from(w.len() - body_start)
                .map_err(|_| DataError::InternalError("snapshot body exceeds u32::MAX".into()))?;
            w.patch_u32(len_pos, body_len);
            w.write_u64(entry.session_id);
            w.write_u64(entry.standalone_expires_at_ms);
        }

        let FrozenSessions {
            next_session_id,
            entries: sess_entries,
            fenced_sessions,
            highest_epochs,
            mut held_locks,
        } = self.sessions;
        w.write_u64(next_session_id);
        w.write_u32(sess_entries.len() as u32);
        for s in sess_entries {
            w.write_u64(s.session_id);
            w.write_u64(s.ttl_ms);
            w.write_u64(s.expires_at_ms);
            w.write_str(&s.label);
        }
        // Optional trailing section (omitted when all three tables are empty): per-session
        // fencing bindings, highest per-job placement epochs, and session-bound lock ownership.
        if !fenced_sessions.is_empty() || !highest_epochs.is_empty() || !held_locks.is_empty() {
            held_locks.sort_unstable_by(|a, b| (a.0, a.1, &a.3).cmp(&(b.0, b.1, &b.3)));
            w.write_u32(fenced_sessions.len() as u32);
            for (sid, job_id, fence) in fenced_sessions {
                w.write_u64(sid);
                w.write_u16(job_id.shard);
                w.write_u64(job_id.sequence);
                w.write_u64(fence.incarnation);
                w.write_u64(fence.epoch);
            }
            w.write_u32(highest_epochs.len() as u32);
            for (job_id, fence) in highest_epochs {
                w.write_u16(job_id.shard);
                w.write_u64(job_id.sequence);
                w.write_u64(fence.incarnation);
                w.write_u64(fence.epoch);
            }
            w.write_u32(held_locks.len() as u32);
            for (sid, oid, token, holder_id) in held_locks {
                w.write_u64(sid);
                w.write_u64(oid);
                w.write_u64(token);
                w.write_str(&holder_id);
            }
        }

        let checksum = crc32c(w.as_slice());
        w.write_u32(checksum);
        Ok(w.into_vec())
    }
}

/// Exact serialized byte size of the `SessionTable` section in an `RVDS` v3 snapshot,
/// including the optional trailing fencing, placement-epoch, and session-bound held-lock tables.
fn estimated_sessions_snapshot_bytes(sessions: &SessionTable) -> usize {
    let sess_entries = sessions.entries();
    let mut total = 12usize; // next_session_id(8) + count(4)
    let mut fenced_count = 0usize;
    let mut held_locks_count = 0usize;
    let mut held_locks_bytes = 0usize;
    for s in sess_entries {
        // session_id(8) + ttl_ms(8) + expires_at_ms(8) + label_len(4) + label
        total = total.saturating_add(28).saturating_add(s.label.len());
        if s.fencing.is_some() {
            fenced_count += 1;
        }
        for (_, holder_id) in s.held_locks.keys() {
            held_locks_count += 1;
            // session_id(8) + object_id(8) + token(8) + holder_id_len(4) + holder_id
            held_locks_bytes = held_locks_bytes
                .saturating_add(28)
                .saturating_add(holder_id.len());
        }
    }
    let highest_epochs_count = sessions.highest_fences().len();
    if fenced_count > 0 || highest_epochs_count > 0 || held_locks_count > 0 {
        // Three u32 section counts (12) + fenced(34 each) + highest_epochs(26 each) + held_locks.
        total = total
            .saturating_add(12)
            .saturating_add(fenced_count.saturating_mul(34))
            .saturating_add(highest_epochs_count.saturating_mul(26))
            .saturating_add(held_locks_bytes);
    }
    total
}

/// Compute the pre-check ceiling for `estimated_snapshot_bytes()` given a clamped
/// `max_snapshot_bytes` limit.
///
/// For limits >= 1 MiB, subtracts [`RAFT_SNAPSHOT_SAFETY_MARGIN_BYTES`] (64 KiB) so minor
/// framing/lock-metadata variance never triggers a wasted synchronous `encode_snapshot()`.
/// For smaller limits, caps the margin at `max_snapshot_bytes / 16` so valid small ceilings
/// (e.g. <= 64 KiB) never underflow to `0` and silently disable compaction.
#[inline]
fn effective_raft_snapshot_ceiling(max_snapshot_bytes: u64) -> u64 {
    let margin = RAFT_SNAPSHOT_SAFETY_MARGIN_BYTES.min(max_snapshot_bytes / 16);
    max_snapshot_bytes.saturating_sub(margin)
}

/// Compute the effective applied-bytes trigger for automatic Raft compaction.
///
/// Only the adaptive `2 * last_snapshot_bytes` term is capped at `2 * max_snapshot_bytes`;
/// the configured `cfg_compact_bytes` floor (e.g. default `64 MiB` or higher operator values)
/// is never clamped downward.
#[inline]
fn effective_raft_compact_bytes(
    cfg_compact_bytes: u64,
    last_snapshot_bytes: u64,
    max_snapshot_bytes: u64,
) -> u64 {
    if cfg_compact_bytes >= RAFT_COMPACT_ADAPTIVE_MIN_CFG_BYTES && last_snapshot_bytes > 0 {
        let adaptive = last_snapshot_bytes
            .saturating_mul(2)
            .min(max_snapshot_bytes.saturating_mul(2));
        cfg_compact_bytes.max(adaptive)
    } else {
        cfg_compact_bytes
    }
}

#[cfg(test)]
#[path = "../tests/schedules/abandoned.rs"]
mod abandoned;

#[cfg(test)]
#[path = "../tests/schedules/parked_export.rs"]
pub(crate) mod parked_export;

#[cfg(test)]
#[path = "../tests/schedules/export_boundary.rs"]
mod export_boundary;

#[cfg(test)]
#[path = "../tests/schedules/zero_wait.rs"]
mod zero_wait;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::StatusCode;
    use crate::proto::{FRAME_HEADER_LEN, RawFrameHeader, write_frame};
    use crate::server::{BoundAddress, DataServer, DataServerHandle, ListenEndpoint};
    use crate::{DataClient, DurabilityMode};
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::path::{Path, PathBuf};

    pub(super) struct TempDir(pub(super) PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(super) fn fresh_dir(tag: &str) -> TempDir {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rvisor-data-svc-{tag}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    struct Node {
        log: Arc<LocalWalDataLog>,
        srv: DataServerHandle,
        client: DataClient,
        counter: u64,
    }

    fn fixture_client(srv: &DataServerHandle) -> DataClient {
        let client = DataClient::connect(srv.bound_addr()).unwrap();
        let timeout = Some(Duration::from_secs(8));
        client.set_timeouts(timeout, timeout).unwrap();
        client
    }

    fn start(dir: &Path) -> Node {
        start_with(
            dir,
            DataServiceConfig::default(),
            Arc::new(SystemClock::new()),
        )
    }

    fn start_with(dir: &Path, cfg: DataServiceConfig, clock: Arc<dyn Clock>) -> Node {
        start_with_mode(dir, DurabilityMode::WalFdatasyncGroupCommit, cfg, clock)
    }

    fn start_with_mode(
        dir: &Path,
        mode: DurabilityMode,
        cfg: DataServiceConfig,
        clock: Arc<dyn Clock>,
    ) -> Node {
        let log = Arc::new(LocalWalDataLog::open(dir, mode).unwrap());
        let svc = DataService::open(
            cfg,
            Arc::clone(&log) as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            clock,
        )
        .unwrap();
        let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::new(svc))
            .unwrap()
            .spawn();
        let mut client = fixture_client(&srv);
        let req = CreateOrOpenReq::named(ObjectKind::Counter, "sync", "c");
        let counter = client.create_or_open(&req).unwrap().object_id;
        Node {
            log,
            srv,
            client,
            counter,
        }
    }

    impl Node {
        fn counter(&mut self) -> i64 {
            self.client.counter_get(self.counter, false).unwrap()
        }

        fn counter_after_restart(self, dir: &Path) -> i64 {
            self.srv.shutdown();
            drop(self.log);
            let mut node = start(dir);
            let value = node.client.counter_get(self.counter, false).unwrap();
            node.srv.shutdown();
            value
        }

        /// Durable `CounterAdd`s pipelined in one write; returns each reply's status.
        fn pipelined_adds(&self, deltas: &[i64]) -> Vec<StatusCode> {
            self.pipelined_counter_adds(deltas.iter().map(|&delta| (self.counter, delta)))
                .into_iter()
                .map(|r| r.map_or_else(|e| e, |_| StatusCode::Ok))
                .collect()
        }

        fn pipelined_counter_adds(
            &self,
            adds: impl ExactSizeIterator<Item = (u64, i64)>,
        ) -> Vec<Result<i64, StatusCode>> {
            let frames = adds.map(|(object_id, delta)| {
                let mut payload = BinWriter::with_capacity(16);
                payload.write_u64(object_id);
                payload.write_i64(delta);
                (Opcode::CounterAdd, payload)
            });
            self.pipelined_frames(frames)
                .into_iter()
                .map(|r| r.map(|body| BinReader::new(&body).read_i64().unwrap()))
                .collect()
        }

        fn pipelined_frames(
            &self,
            frames: impl ExactSizeIterator<Item = (Opcode, BinWriter)>,
        ) -> Vec<Result<Vec<u8>, StatusCode>> {
            let BoundAddress::Tcp(addr) = self.srv.bound_addr() else {
                panic!("tcp listener");
            };
            let timeout = Duration::from_secs(8);
            let mut stream = TcpStream::connect_timeout(addr, timeout).unwrap();
            stream.set_read_timeout(Some(timeout)).unwrap();
            stream.set_write_timeout(Some(timeout)).unwrap();
            let count = frames.len();
            let mut wire = Vec::new();
            for (stream_id, (opcode, payload)) in (1..).zip(frames) {
                let hdr =
                    FrameHeader::request(opcode, FLAG_DURABLE, stream_id, payload.len() as u32);
                write_frame(&mut wire, &hdr, payload.as_slice()).unwrap();
            }
            stream.write_all(&wire).unwrap();
            (0..count)
                .map(|_| {
                    let mut raw = [0u8; FRAME_HEADER_LEN];
                    stream.read_exact(&mut raw).unwrap();
                    let hdr = RawFrameHeader::decode(&raw).validate(true).unwrap();
                    let mut body = vec![0u8; hdr.payload_len as usize];
                    stream.read_exact(&mut body).unwrap();
                    if hdr.status == StatusCode::Ok {
                        Ok(body)
                    } else {
                        Err(hdr.status)
                    }
                })
                .collect()
        }
    }

    mod burst_schedules;

    /// One failed sync: the batch is cut off the log and reported not applied. Two (the cut
    /// fails too): reported unknown, and a restart does replay it.
    #[test]
    fn failed_durable_write_is_reported_truly_and_never_applied_twice() {
        for (fails, unknown, after_restart) in [(1, false, 7), (2, true, 47)] {
            let dir = fresh_dir("single");
            let mut node = start(&dir.0);
            assert_eq!(node.client.counter_add(node.counter, 7, true).unwrap(), 7);
            node.log.fail_next_syncs(fails);

            let failed = node.client.counter_add(node.counter, 40, true).unwrap_err();
            assert_eq!(failed.outcome_unknown(), unknown, "{failed:?}");
            let refused = node
                .client
                .counter_add(node.counter, 100, true)
                .unwrap_err();
            assert_eq!(
                refused.status_code(),
                StatusCode::InternalError,
                "{refused:?}"
            );
            assert!(!refused.outcome_unknown());
            assert_eq!(node.counter(), 7);

            assert_eq!(node.counter_after_restart(&dir.0), after_restart);
        }
    }

    #[test]
    fn failed_pipelined_durable_burst_is_reported_truly_and_never_applied_twice() {
        for (fails, status, after_restart) in [
            (1, StatusCode::InternalError, 7),
            (2, StatusCode::Timeout, 47),
        ] {
            let dir = fresh_dir("burst");
            let mut node = start(&dir.0);
            let before = node.log.sync_count();
            assert_eq!(node.pipelined_adds(&[3, 4]), [StatusCode::Ok; 2]);
            assert_eq!(node.log.sync_count() - before, 1, "one burst, one sync");
            node.log.fail_next_syncs(fails);

            assert_eq!(node.pipelined_adds(&[10; 4]), [status; 4]);
            assert_eq!(
                node.pipelined_adds(&[100; 2]),
                [StatusCode::InternalError; 2]
            );
            assert_eq!(node.counter(), 7);

            assert_eq!(node.counter_after_restart(&dir.0), after_restart);
        }
    }

    #[test]
    fn effective_raft_compact_bytes_never_clamps_configured_threshold_down() {
        let max_snap = rvisor_infra_log::raft::MAX_SNAPSHOT_BYTES as u64; // 31.75 MiB
        // Default 64 MiB exceeds 2 * 31.75 MiB (63.5 MiB) and must never be clamped downward.
        assert_eq!(
            effective_raft_compact_bytes(DEFAULT_RAFT_COMPACT_BYTES, 16 * 1024 * 1024, max_snap),
            DEFAULT_RAFT_COMPACT_BYTES
        );
        // Larger operator threshold (128 MiB) must also stay intact.
        assert_eq!(
            effective_raft_compact_bytes(128 * 1024 * 1024, 30 * 1024 * 1024, max_snap),
            128 * 1024 * 1024
        );
        // Smaller >= 1 MiB threshold scales up to 2 * last_snapshot_bytes, capped at 2 * max_snap.
        assert_eq!(
            effective_raft_compact_bytes(4 * 1024 * 1024, 10 * 1024 * 1024, max_snap),
            20 * 1024 * 1024
        );
        assert_eq!(
            effective_raft_compact_bytes(4 * 1024 * 1024, 40 * 1024 * 1024, max_snap),
            max_snap.saturating_mul(2)
        );
        // With DEFAULT_RAFT_MAX_SNAPSHOT_BYTES (128 MiB), 40 MiB snapshot scales up to 80 MiB.
        assert_eq!(
            effective_raft_compact_bytes(
                DEFAULT_RAFT_COMPACT_BYTES,
                40 * 1024 * 1024,
                DEFAULT_RAFT_MAX_SNAPSHOT_BYTES,
            ),
            80 * 1024 * 1024
        );
        assert_eq!(
            effective_raft_compact_bytes(
                DEFAULT_RAFT_COMPACT_BYTES,
                200 * 1024 * 1024,
                DEFAULT_RAFT_MAX_SNAPSHOT_BYTES,
            ),
            DEFAULT_RAFT_MAX_SNAPSHOT_BYTES.saturating_mul(2)
        );
        // Sub-1 MiB test thresholds remain exact.
        assert_eq!(
            effective_raft_compact_bytes(64 * 1024, 10 * 1024 * 1024, max_snap),
            64 * 1024
        );
    }

    #[test]
    fn estimated_snapshot_bytes_matches_encoded_snapshot_with_fenced_sessions_and_held_locks() {
        use crate::catalog::session_holder_id;

        let svc = Arc::new(DataService::in_memory());
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
            .expect("start server")
            .spawn();
        let mut cli = DataClient::connect(server.bound_addr()).expect("connect");

        let job_a = JobId {
            shard: 3,
            sequence: 101,
        };
        let job_b = JobId {
            shard: 7,
            sequence: 202,
        };

        // Open fenced sessions across multiple jobs, plus one plain session and one closed fenced
        // session so highest_placement_epochs has more entries than active fenced_sessions.
        let (sid_plain, _) = cli.open_session(60_000, "plain-session").unwrap();
        let (sid_a1, _) = cli.session_open_fenced(60_000, job_a, 1, 1).unwrap();
        let (sid_a2, _) = cli.session_open_fenced(60_000, job_a, 1, 2).unwrap();
        let (sid_b1, _) = cli.session_open_fenced(60_000, job_b, 1, 5).unwrap();
        cli.close_session(sid_b1).unwrap();
        let _ = (sid_plain, sid_a1);

        // 1. With fenced sessions and placement epochs (no LockObject bodies yet),
        // `estimated_snapshot_bytes()` must match `encode_snapshot()` byte-for-byte.
        let est_sessions_only = svc.estimated_snapshot_bytes();
        let encoded_sessions_only = svc
            .encode_snapshot(18, LeaderTerm(4))
            .expect("encode RVDS v3 snapshot with fenced sessions");
        assert_eq!(
            est_sessions_only,
            encoded_sessions_only.len(),
            "estimated_snapshot_bytes ({est_sessions_only}) must exactly match encoded RVDS v3 snapshot ({}) with fenced sessions and placement epochs",
            encoded_sessions_only.len()
        );

        // 2. Acquire two session-bound locks on different lock objects so `held_locks` is also
        // populated in the RVDS v3 trailing section.
        let lock1 = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "est-v2", "l1"))
            .unwrap();
        let lock2 = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "est-v2", "l2"))
            .unwrap();
        let holder_a2 = session_holder_id(sid_a2);
        cli.lock_acquire(lock1.object_id, &holder_a2, LockMode::Exclusive, 60_000, 0)
            .unwrap();
        cli.lock_acquire(lock2.object_id, &holder_a2, LockMode::Exclusive, 60_000, 0)
            .unwrap();

        let est = svc.estimated_snapshot_bytes();
        let encoded = svc
            .encode_snapshot(19, LeaderTerm(4))
            .expect("encode RVDS v3 snapshot");

        // `LockObject::estimated_snapshot_bytes()` is an upper-bound formula over `LeaseEngine`;
        // subtract only that known per-lock-body slack and assert exact byte-for-byte equality
        // for everything else (header, catalog, sessions, fenced_sessions, placement_epochs, and
        // held_locks).
        let lock_body_slack: usize = {
            let cat = svc.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.by_id
                .values()
                .filter_map(|entry| match &entry.body {
                    PrimitiveBody::Lock(lock) => {
                        let est_body = lock.estimated_snapshot_bytes();
                        let actual_body = lock.encode_snapshot().unwrap().len();
                        Some(est_body - actual_body)
                    }
                    _ => None,
                })
                .sum()
        };
        assert_eq!(
            est - lock_body_slack,
            encoded.len(),
            "estimated_snapshot_bytes minus LockObject body slack must exactly match encoded RVDS v3 snapshot ({}) with fenced sessions, placement epochs, and held locks",
            encoded.len()
        );

        let restored = DataService::in_memory();
        let (idx, term) = restored.restore_snapshot(&encoded).expect("restore");
        assert_eq!(idx, 19);
        assert_eq!(term, LeaderTerm(4));
        assert_eq!(restored.estimated_snapshot_bytes(), est);

        drop(cli);
        drop(server);
    }

    #[test]
    fn effective_raft_snapshot_ceiling_handles_small_and_large_limits() {
        assert_eq!(effective_raft_snapshot_ceiling(0), 0);
        // Valid small ceilings (<= 64 KiB) must not underflow to 0 and disable compaction.
        assert_eq!(effective_raft_snapshot_ceiling(4 * 1024), 4 * 1024 - 256);
        assert_eq!(
            effective_raft_snapshot_ceiling(64 * 1024),
            64 * 1024 - 4 * 1024
        );
        // >= 1 MiB applies the full 64 KiB safety margin.
        assert_eq!(
            effective_raft_snapshot_ceiling(1024 * 1024),
            1024 * 1024 - RAFT_SNAPSHOT_SAFETY_MARGIN_BYTES
        );
        assert_eq!(
            effective_raft_snapshot_ceiling(DEFAULT_RAFT_MAX_SNAPSHOT_BYTES),
            DEFAULT_RAFT_MAX_SNAPSHOT_BYTES - RAFT_SNAPSHOT_SAFETY_MARGIN_BYTES
        );
    }

    #[test]
    fn estimated_snapshot_bytes_matches_when_only_one_v2_trailing_table_is_non_empty() {
        use crate::catalog::session_holder_id;

        // Case A: ONLY `highest_placement_epochs` is non-empty (fenced session opened then closed;
        // `fenced_sessions` and `held_locks` are both empty).
        {
            let svc = Arc::new(DataService::in_memory());
            let server =
                DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
                    .expect("start server")
                    .spawn();
            let mut cli = DataClient::connect(server.bound_addr()).expect("connect");

            let job = JobId {
                shard: 2,
                sequence: 77,
            };
            let (sid, _) = cli.session_open_fenced(60_000, job, 1, 9).unwrap();
            cli.close_session(sid).unwrap();

            let est = svc.estimated_snapshot_bytes();
            let encoded = svc.encode_snapshot(5, LeaderTerm(2)).expect("encode");
            assert_eq!(
                est,
                encoded.len(),
                "estimated_snapshot_bytes must match exact RVDS v3 size when only highest_placement_epochs is non-empty"
            );

            drop(cli);
            drop(server);
        }

        // Case B: ONLY `held_locks` is non-empty (plain unfenced session holds a session-bound lock;
        // `fenced_sessions` and `highest_placement_epochs` are both empty).
        {
            let svc = Arc::new(DataService::in_memory());
            let server =
                DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
                    .expect("start server")
                    .spawn();
            let mut cli = DataClient::connect(server.bound_addr()).expect("connect");

            let (sid_plain, _) = cli.open_session(60_000, "plain-lock-holder").unwrap();
            let lock = cli
                .create_or_open(&CreateOrOpenReq::named(
                    ObjectKind::Lock,
                    "est-v2-only-locks",
                    "l1",
                ))
                .unwrap();
            let holder = session_holder_id(sid_plain);
            cli.lock_acquire(lock.object_id, &holder, LockMode::Exclusive, 60_000, 0)
                .unwrap();

            let est = svc.estimated_snapshot_bytes();
            let encoded = svc.encode_snapshot(6, LeaderTerm(2)).expect("encode");
            let lock_body_slack: usize = {
                let cat = svc.catalog.read().unwrap_or_else(|e| e.into_inner());
                cat.by_id
                    .values()
                    .filter_map(|entry| match &entry.body {
                        PrimitiveBody::Lock(l) => {
                            Some(l.estimated_snapshot_bytes() - l.encode_snapshot().unwrap().len())
                        }
                        _ => None,
                    })
                    .sum()
            };
            assert_eq!(
                est - lock_body_slack,
                encoded.len(),
                "estimated_snapshot_bytes minus LockObject body slack must match exact RVDS v3 size when only held_locks is non-empty"
            );

            drop(cli);
            drop(server);
        }
    }

    #[test]
    fn frozen_snapshot_point_in_time_isolation_and_byte_identity() {
        use crate::catalog::session_holder_id;

        let svc = Arc::new(DataService::in_memory());
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
            .expect("start server")
            .spawn();
        let mut cli = DataClient::connect(server.bound_addr()).expect("connect");

        // Open a regular session + a fenced session.
        let (sid_plain, _) = cli.open_session(60_000, "plain-sess").unwrap();
        let job = JobId {
            shard: 3,
            sequence: 42,
        };
        let (sid_fenced, _) = cli.session_open_fenced(60_000, job, 1, 1).unwrap();

        // Populate all 7 primitive types + an ephemeral object + an extra object to delete later.
        let ring = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "iso", "r"))
            .unwrap();
        cli.ring_append_batch(ring.object_id, &[b"r0", b"r1", b"r2", b"r3"], true)
            .unwrap();
        let fetched = cli
            .ring_fetch(ring.object_id, "reader-a", 0, 2, 1024, 0)
            .unwrap();
        assert_eq!(fetched.items.len(), 2);

        let queue = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "iso", "q"))
            .unwrap();
        cli.queue_put_batch(queue.object_id, &[b"q0", b"q1", b"q2"], true)
            .unwrap();
        let in_flight = cli
            .queue_get(queue.object_id, "worker-a", 1, 0, 30_000, false)
            .unwrap();
        assert_eq!(in_flight.len(), 1);

        let dict = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "iso", "d"))
            .unwrap();
        cli.dict_put(
            dict.object_id,
            &[
                (b"k1".to_vec(), b"v1".to_vec()),
                (b"k2".to_vec(), b"v2".to_vec()),
                (b"k_del".to_vec(), b"gone".to_vec()),
            ],
            true,
        )
        .unwrap();
        cli.dict_delete(dict.object_id, &[b"k_del"], true).unwrap();

        let eph_dict = cli
            .create_or_open(&CreateOrOpenReq::ephemeral(
                ObjectKind::Dict,
                "iso",
                sid_plain,
            ))
            .unwrap();
        cli.dict_put(
            eph_dict.object_id,
            &[(b"ek".to_vec(), b"ev".to_vec())],
            true,
        )
        .unwrap();

        let to_delete = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "iso", "doomed"))
            .unwrap();
        cli.dict_put(
            to_delete.object_id,
            &[(b"stay".to_vec(), b"yes".to_vec())],
            true,
        )
        .unwrap();

        let counter = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "iso", "c"))
            .unwrap();
        assert_eq!(cli.counter_add(counter.object_id, 42, true).unwrap(), 42);

        let lock = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "iso", "l"))
            .unwrap();
        let fenced_holder = session_holder_id(sid_fenced);
        let lock_grant = cli
            .lock_acquire(
                lock.object_id,
                &fenced_holder,
                LockMode::Exclusive,
                30_000,
                0,
            )
            .unwrap();

        let rlock = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::RLock, "iso", "rl"))
            .unwrap();
        let rlock_g1 = cli
            .lock_acquire(rlock.object_id, "rh", LockMode::Exclusive, 30_000, 0)
            .unwrap();
        let _rlock_g2 = cli
            .lock_acquire(rlock.object_id, "rh", LockMode::Exclusive, 30_000, 0)
            .unwrap();

        let rwlock = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::RWLock, "iso", "rwl"))
            .unwrap();
        let rw_g1 = cli
            .lock_acquire(rwlock.object_id, "sh1", LockMode::Shared, 30_000, 0)
            .unwrap();
        let _rw_g2 = cli
            .lock_acquire(rwlock.object_id, "sh2", LockMode::Shared, 30_000, 0)
            .unwrap();

        let fut_resolved = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Future, "iso", "f-res"))
            .unwrap();
        cli.future_resolve(
            fut_resolved.object_id,
            fut_resolved.write_token,
            false,
            0,
            b"done-val",
        )
        .unwrap();
        let sub = cli
            .future_subscribe(fut_resolved.object_id, fut_resolved.read_token, "sub-1", 0)
            .unwrap();
        assert!(sub.delivered);
        assert!(
            cli.future_ack_notification(fut_resolved.object_id, sub.delivery_id)
                .unwrap()
        );

        let fut_pending = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Future, "iso", "f-pend"))
            .unwrap();

        // Capture point-in-time frozen snapshot AND synchronous baseline BEFORE mutations.
        let frozen = svc
            .capture_frozen_snapshot(77, LeaderTerm(5))
            .expect("capture frozen snapshot");
        let expected_bytes = svc
            .encode_snapshot(77, LeaderTerm(5))
            .expect("encode baseline snapshot");

        // Mutate EVERY primitive, catalog, and session AFTER capture.
        cli.ring_append_batch(ring.object_id, &[b"r4-post", b"r5-post"], true)
            .unwrap();
        let _ = cli
            .ring_fetch(ring.object_id, "reader-a", 2, 4, 1024, 0)
            .unwrap();
        cli.queue_put_batch(queue.object_id, &[b"q3-post"], true)
            .unwrap();
        assert_eq!(
            cli.queue_ack(queue.object_id, &[in_flight[0].delivery_id], true)
                .unwrap(),
            1
        );
        cli.dict_put(
            dict.object_id,
            &[
                (b"k1".to_vec(), b"v1-mutated".to_vec()),
                (b"k_new".to_vec(), b"post".to_vec()),
            ],
            true,
        )
        .unwrap();
        cli.dict_delete(dict.object_id, &[b"k2"], true).unwrap();
        assert_eq!(cli.counter_add(counter.object_id, 100, true).unwrap(), 142);
        cli.lock_release(lock.object_id, &fenced_holder, lock_grant.fencing_token)
            .unwrap();
        cli.lock_acquire(
            lock.object_id,
            "other-holder",
            LockMode::Exclusive,
            30_000,
            0,
        )
        .unwrap();
        cli.lock_release(rlock.object_id, "rh", rlock_g1.fencing_token)
            .unwrap();
        cli.lock_release(rwlock.object_id, "sh1", rw_g1.fencing_token)
            .unwrap();
        cli.future_resolve(
            fut_pending.object_id,
            fut_pending.write_token,
            false,
            0,
            b"late-resolution",
        )
        .unwrap();
        let _ = cli
            .future_subscribe(
                fut_resolved.object_id,
                fut_resolved.read_token,
                "sub-post",
                0,
            )
            .unwrap();
        let _post_obj = cli
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Counter,
                "iso",
                "post-only",
            ))
            .unwrap();
        cli.delete_object(to_delete.object_id).unwrap();
        cli.close_session(sid_plain).unwrap();
        let _ = cli.open_session(60_000, "post-sess").unwrap();
        let _ = cli.session_open_fenced(60_000, job, 1, 2).unwrap();

        // Encode frozen snapshot AFTER all post-capture mutations and verify byte-for-byte identity.
        let frozen_bytes = frozen.encode().expect("encode frozen snapshot");
        assert_eq!(
            frozen_bytes, expected_bytes,
            "frozen snapshot bytes must be byte-for-byte identical to pre-mutation encode_snapshot"
        );

        // Restore frozen snapshot into a fresh DataService and verify zero mutation leakage.
        let restored_svc = Arc::new(DataService::in_memory());
        let (r_idx, r_term) = restored_svc
            .restore_snapshot(&frozen_bytes)
            .expect("restore frozen snapshot");
        assert_eq!(r_idx, 77);
        assert_eq!(r_term, LeaderTerm(5));

        let restored_srv = DataServer::bind(
            ListenEndpoint::Tcp("127.0.0.1:0".into()),
            Arc::clone(&restored_svc),
        )
        .expect("start restored server")
        .spawn();
        let mut rcli = DataClient::connect(restored_srv.bound_addr()).expect("connect restored");

        // Ring: 4 items (r0..r3), no r4-post/r5-post.
        let r_stats = rcli.ring_stats(ring.object_id).unwrap();
        assert_eq!(r_stats.len, 4);
        let r_items = rcli
            .ring_fetch(ring.object_id, "verify", 0, 10, 4096, 0)
            .unwrap();
        let payloads: Vec<&[u8]> = r_items.items.iter().map(|i| i.payload.as_slice()).collect();
        assert_eq!(payloads, vec![b"r0".as_slice(), b"r1", b"r2", b"r3"]);

        // Queue: 3 items (q0..q2, with q0 folded back from in-flight), no q3-post.
        let q_stats = rcli.queue_stats(queue.object_id).unwrap();
        assert_eq!(q_stats.queued, 3);
        assert_eq!(q_stats.total_acked, 0);

        // Dict: k1=v1, k2=v2, no k_new, no k_del.
        let got = rcli
            .dict_get(
                dict.object_id,
                &[b"k1".as_slice(), b"k2", b"k_new", b"k_del"],
                false,
            )
            .unwrap();
        assert_eq!(
            got[0].as_ref().map(|x| x.value.as_slice()),
            Some(b"v1".as_slice())
        );
        assert_eq!(
            got[1].as_ref().map(|x| x.value.as_slice()),
            Some(b"v2".as_slice())
        );
        assert!(got[2].is_none());
        assert!(got[3].is_none());

        // Ephemeral dict + doomed dict still exist; post-only counter does not.
        let eph_got = rcli.dict_get(eph_dict.object_id, &[b"ek"], false).unwrap();
        assert_eq!(
            eph_got[0].as_ref().map(|x| x.value.as_slice()),
            Some(b"ev".as_slice())
        );
        let doomed_got = rcli
            .dict_get(to_delete.object_id, &[b"stay"], false)
            .unwrap();
        assert_eq!(
            doomed_got[0].as_ref().map(|x| x.value.as_slice()),
            Some(b"yes".as_slice())
        );

        // Counter: 42 (not 142).
        assert_eq!(rcli.counter_get(counter.object_id, false).unwrap(), 42);

        // Lock: still held by fenced_holder at original fencing token.
        let chk = rcli
            .lock_check(lock.object_id, &fenced_holder, lock_grant.fencing_token)
            .unwrap();
        assert_eq!(chk.fencing_token, lock_grant.fencing_token);

        // Futures: fut_resolved is resolved with "done-val"; fut_pending is still unresolved.
        let aw_res = rcli
            .future_await(fut_resolved.object_id, fut_resolved.read_token, 0)
            .unwrap();
        assert!(aw_res.resolved);
        assert_eq!(aw_res.payload, b"done-val");
        let aw_pend = rcli
            .future_await(fut_pending.object_id, fut_pending.read_token, 0)
            .unwrap();
        assert!(!aw_pend.resolved);

        // Plain session is still active in restored service.
        rcli.heartbeat_session(sid_plain, 60_000).unwrap();

        drop(rcli);
        drop(restored_srv);
        drop(cli);
        drop(server);
    }

    #[test]
    fn try_ring_fetch_or_park_enforces_reserved_role_and_reader_id_rules() {
        use crate::ring::RingWaiterHandle;
        use rvisor_infra_svid::SvidRoleKind;

        struct NoopWaiter;
        impl RingWaiterHandle for NoopWaiter {
            fn is_cancelled(&self) -> bool {
                false
            }
            fn complete(self: Box<Self>, _res: Result<Vec<u8>, DataError>) {}
        }

        let encode_fetch = |object_id: u64,
                            reader_id: &str,
                            from_seq: u64,
                            max_items: u32,
                            max_bytes: u32,
                            wait_ms: u32| {
            let mut w = BinWriter::with_capacity(64);
            w.write_u64(object_id);
            w.write_str(reader_id);
            w.write_u64(from_seq);
            w.write_u32(max_items);
            w.write_u32(max_bytes);
            w.write_u32(wait_ms);
            w.into_vec()
        };

        let svc = DataService::in_memory();
        let ring = svc
            .create_or_open_internal(CreateOrOpenReq::named(
                ObjectKind::Ring,
                "rvisor.control",
                "ctrl-ring",
            ))
            .expect("create reserved ring");

        let mut out = BinWriter::with_capacity(256);

        let call_must_not_park = |caller: Caller<'_>, payload: &[u8], out: &mut BinWriter| {
            let mut parked = false;
            let res = svc
                .try_ring_fetch_or_park::<_, ()>(
                    caller,
                    0,
                    payload,
                    out,
                    |reader_id, from_seq, start_seq, item_limit, byte_budget, deadline, spiller| {
                        parked = true;
                        Ok(AsyncRingWaiter {
                            conn_id: 1,
                            stream_id: 1,
                            reader_id,
                            from_seq,
                            start_seq,
                            item_limit,
                            byte_budget,
                            deadline,
                            spiller,
                            handle: Box::new(NoopWaiter),
                        })
                    },
                )
                .unwrap();
            assert!(!parked, "refused or ready call must not park a waiter");
            res
        };

        let expect_refused = |res: Result<TryRingFetch, DataError>, ctx: &str| match res {
            Err(e) => e,
            Ok(_) => panic!("{ctx}: expected refusal, got Ok"),
        };

        // Empty ring with wait_ms = 5_000: refused callers must fail immediately without parking.
        for reader_id in ["", "w-cur"] {
            let payload = encode_fetch(ring.object_id, reader_id, 0, 10, 4096, 5_000);
            let err = expect_refused(
                call_must_not_park(Caller::Role(SvidRoleKind::Worker), &payload, &mut out),
                "worker try_ring_fetch_or_park",
            );
            assert_eq!(err.status_code(), StatusCode::NotFound);
        }
        let named_wait = encode_fetch(ring.object_id, "api-cur", 0, 10, 4096, 5_000);
        let err = expect_refused(
            call_must_not_park(
                Caller::Role(SvidRoleKind::Autoscaler),
                &named_wait,
                &mut out,
            ),
            "autoscaler named try_ring_fetch_or_park",
        );
        assert_eq!(err.status_code(), StatusCode::Unauthorized);
        let msg = err.to_string();
        assert!(msg.contains("autoscaler") && msg.contains("reserved"));

        // Append two entries and let `api` advance `"api-cur"` to seq 1.
        let mut append_req = BinWriter::with_capacity(32);
        append_req.write_u64(ring.object_id);
        append_req.write_u32(2);
        append_req.write_bytes(b"e0");
        append_req.write_bytes(b"e1");
        let (res, _) = svc.dispatch_frame_for_caller(
            1,
            Caller::Role(SvidRoleKind::Api),
            Opcode::RingAppend,
            0,
            1,
            append_req.into_vec(),
            &mut out,
        );
        res.expect("api append");

        let api_fetch_one = encode_fetch(ring.object_id, "api-cur", u64::MAX, 1, 4096, 0);
        assert!(matches!(
            call_must_not_park(Caller::Role(SvidRoleKind::Api), &api_fetch_one, &mut out),
            Ok(TryRingFetch::Ready)
        ));

        // Non-empty ring: worker still gets NotFound; autoscaler with reader_id gets Unauthorized;
        // autoscaler with empty reader_id and explicit from_seq reads without moving api's cursor.
        for reader_id in ["", "api-cur"] {
            let payload = encode_fetch(ring.object_id, reader_id, 0, 10, 4096, 0);
            let err = expect_refused(
                call_must_not_park(Caller::Role(SvidRoleKind::Worker), &payload, &mut out),
                "worker non-empty try_ring_fetch_or_park",
            );
            assert_eq!(err.status_code(), StatusCode::NotFound);
        }

        let as_named = encode_fetch(ring.object_id, "api-cur", 0, 10, 4096, 0);
        let err = expect_refused(
            call_must_not_park(Caller::Role(SvidRoleKind::Autoscaler), &as_named, &mut out),
            "autoscaler named non-empty try_ring_fetch_or_park",
        );
        assert_eq!(err.status_code(), StatusCode::Unauthorized);

        let as_anon = encode_fetch(ring.object_id, "", 0, 10, 4096, 0);
        assert!(matches!(
            call_must_not_park(Caller::Role(SvidRoleKind::Autoscaler), &as_anon, &mut out),
            Ok(TryRingFetch::Ready)
        ));
        let mut r = BinReader::new(out.as_slice());
        assert_eq!(r.read_u64().unwrap(), 2);
        assert_eq!(r.read_u64().unwrap(), 2);
        assert_eq!(r.read_u32().unwrap(), 2);
        assert_eq!(r.read_u64().unwrap(), 0);
        assert_eq!(r.read_bytes_slice().unwrap(), b"e0");
        assert_eq!(r.read_u64().unwrap(), 1);
        assert_eq!(r.read_bytes_slice().unwrap(), b"e1");
        r.finish().unwrap();

        // `api`'s cursor for `"api-cur"` must still be at seq 1.
        let api_fetch_next = encode_fetch(ring.object_id, "api-cur", u64::MAX, 10, 4096, 0);
        assert!(matches!(
            call_must_not_park(Caller::Role(SvidRoleKind::Api), &api_fetch_next, &mut out),
            Ok(TryRingFetch::Ready)
        ));
        let mut r = BinReader::new(out.as_slice());
        assert_eq!(r.read_u64().unwrap(), 2);
        assert_eq!(r.read_u64().unwrap(), 2);
        assert_eq!(r.read_u32().unwrap(), 1);
        assert_eq!(r.read_u64().unwrap(), 1);
        assert_eq!(r.read_bytes_slice().unwrap(), b"e1");
        r.finish().unwrap();
    }

    thread_local! {
        pub(super) static CHECK_SCAN_HOLDS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[test]
    fn a_scan_bounds_its_walk_over_pending_names() {
        let svc = DataService::in_memory();
        let prefix = "x\u{d7ff}\u{10ffff}";
        let make_name = |i: usize| format!("{prefix}{i:04}");
        let mut ids = Vec::new();
        for i in 0..=4100 {
            let name = make_name(i);
            let id = svc
                .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "test", name))
                .unwrap()
                .object_id;
            svc.catalog.read().unwrap().by_id[&id]
                .logged_in_wal_fast
                .store(i == 0, Ordering::Release);
            ids.push(id);
        }
        let scan = |prefix, after: Option<&str>, limit| {
            let mut req = BinWriter::new();
            req.write_str("test");
            req.write_u8(0);
            req.write_str(prefix);
            req.write_opt_str(after);
            req.write_u32(limit);
            let mut out = BinWriter::new();
            CHECK_SCAN_HOLDS.set(true);
            svc.handle_object_scan(Caller::None, true, false, req.as_slice(), &mut out)
                .unwrap();
            CHECK_SCAN_HOLDS.set(false);
            let mut r = BinReader::new(out.as_slice());
            let done = r.read_bool_u8("done").unwrap();
            let cursor = r.read_string().unwrap();
            let mut names = Vec::new();
            for _ in 0..r.read_u32().unwrap() {
                r.read_u64().unwrap();
                r.read_u8().unwrap();
                r.read_u8().unwrap();
                names.push(r.read_string().unwrap());
                r.read_u64().unwrap();
            }
            r.finish().unwrap();
            (done, cursor, names)
        };
        assert_eq!(scan("", None, 1), (false, make_name(0), vec![make_name(0)]));
        let last = svc.lookup_object_unchecked(ids[4100]).unwrap();
        last.logged_in_wal_fast.store(true, Ordering::Release);
        assert_eq!(
            scan(prefix, Some(&make_name(0)), 1),
            (true, make_name(4100), vec![make_name(4100)])
        );
        last.logged_in_wal_fast.store(false, Ordering::Release);
        svc.create_or_open_internal(CreateOrOpenReq::named(
            ObjectKind::Counter,
            "test",
            "x\u{e000}",
        ))
        .unwrap();
        // Exactly 4096 pending names remain in the prefix, followed by an unrelated name.
        assert_eq!(
            scan(prefix, Some(&make_name(4)), 1),
            (true, String::new(), vec![])
        );
        // Place visible rows immediately on either side of the first page's budget.
        for i in [MAX_OBJECT_SCAN_EXAMINED - 1, MAX_OBJECT_SCAN_EXAMINED] {
            svc.catalog.read().unwrap().by_id[&ids[i]]
                .logged_in_wal_fast
                .store(true, Ordering::Release);
        }
        assert_eq!(
            scan(prefix, None, 3),
            (false, make_name(4095), vec![make_name(0), make_name(4095)])
        );
        assert_eq!(
            scan(prefix, Some(&make_name(4095)), 1),
            (true, make_name(4096), vec![make_name(4096)])
        );
    }

    #[test]
    fn delete_object_removes_entry_from_by_name() {
        let svc = DataService::in_memory();

        let a_id = svc
            .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Dict, "ns-rm", "a"))
            .unwrap()
            .object_id;
        let b_id = svc
            .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Dict, "ns-rm", "b"))
            .unwrap()
            .object_id;

        let mut out = BinWriter::with_capacity(64);
        let mut del_a = BinWriter::with_capacity(8);
        del_a.write_u64(a_id);
        svc.dispatch_frame_for_conn(1, Opcode::DeleteObject, 0, 1, del_a.into_vec(), &mut out)
            .0
            .unwrap();
        {
            let cat = svc.catalog.read().unwrap();
            assert_eq!(cat.get_by_name("ns-rm", "a"), None);
            assert_eq!(cat.get_by_name("ns-rm", "b"), Some(b_id));
        }

        let mut del_b = BinWriter::with_capacity(8);
        del_b.write_u64(b_id);
        out.clear();
        svc.dispatch_frame_for_conn(1, Opcode::DeleteObject, 0, 2, del_b.into_vec(), &mut out)
            .0
            .unwrap();
        {
            let cat = svc.catalog.read().unwrap();
            assert_eq!(cat.get_by_name("ns-rm", "b"), None);
            assert!(
                !cat.by_name.contains_key("ns-rm"),
                "empty namespace map must be removed on last delete"
            );
        }
    }

    #[test]
    fn an_entry_that_left_the_catalog_cannot_register_with_the_reaper_again() {
        let svc = DataService::in_memory();
        let oid = svc
            .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q"))
            .unwrap()
            .object_id;
        let entry = |svc: &DataService| Arc::clone(&svc.catalog.read().unwrap().by_id[&oid]);

        let replaced = entry(&svc);
        let snap = svc
            .capture_frozen_snapshot(1, LeaderTerm(1))
            .unwrap()
            .encode()
            .unwrap();
        svc.restore_snapshot(&snap).unwrap();
        svc.reaper.register_leader(&replaced);
        svc.reaper.unregister_leader_if_idle(&replaced);
        assert!(svc.reaper.leader.lock().unwrap().is_empty());
        assert_eq!(
            replaced.reaper_state.load(Ordering::Acquire),
            REAPER_RETIRED
        );

        let deleted = entry(&svc);
        svc.reaper.register_leader(&deleted);
        let mut del = BinWriter::with_capacity(8);
        del.write_u64(oid);
        let mut out = BinWriter::with_capacity(8);
        svc.dispatch_frame_for_conn(1, Opcode::DeleteObject, 0, 1, del.into_vec(), &mut out)
            .0
            .unwrap();
        svc.reaper.register_leader(&deleted);
        assert!(svc.reaper.leader.lock().unwrap().is_empty());
    }
    /// The storage lead's probe from the second review of #1931. A delete has taken its entry
    /// out of the catalog and not yet retired it when a restore reinstalls the id: the late
    /// `retire` must not remove the restored entry's slot. It is why the registry is keyed per
    /// entry and not per object id.
    #[test]
    fn retiring_a_deleted_entry_after_a_restore_keeps_the_restored_one() {
        let svc = DataService::in_memory();
        let oid = svc
            .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q"))
            .unwrap()
            .object_id;
        let mut put = BinWriter::with_capacity(32);
        put.write_u64(oid);
        put.write_u64(3_600_000);
        put.write_u32(1);
        put.write_bytes(b"m");
        let mut out = BinWriter::with_capacity(32);
        svc.dispatch_frame_for_conn(1, Opcode::QueuePut, 0, 1, put.into_vec(), &mut out)
            .0
            .unwrap();
        let snap = svc
            .capture_frozen_snapshot(1, LeaderTerm(1))
            .unwrap()
            .encode()
            .unwrap();

        // The delete handler's two steps, with a restore between them.
        let deleted = svc.catalog.write().unwrap().by_id.remove(&oid).unwrap();
        svc.restore_snapshot(&snap).unwrap();
        svc.reaper.retire(&deleted);

        let restored = Arc::clone(&svc.catalog.read().unwrap().by_id[&oid]);
        assert!(restored.needs_leader_tick());
        let report = svc.reaper_verify_coverage();
        assert!(report.is_complete(), "{report:?}");
    }

    /// `register_in` looks at the entry's state before it takes the registry's lock and again
    /// under it. A retire that gets the lock in between must win.
    #[test]
    fn a_register_that_waits_for_the_lock_behind_a_retire_does_not_put_the_entry_back() {
        let svc = DataService::in_memory();
        let oid = svc
            .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q"))
            .unwrap()
            .object_id;
        let entry = Arc::clone(&svc.catalog.read().unwrap().by_id[&oid]);
        assert_eq!(entry.reaper_state.load(Ordering::Acquire), REAPER_IDLE);

        let held = svc.reaper.leader.lock().unwrap();
        std::thread::scope(|s| {
            let registering = s.spawn(|| svc.reaper.register_leader(&entry));
            // Long enough for the register to pass its first look and wait for the lock. If it
            // has not, it sees the retired state at once and the test passes without the race.
            std::thread::sleep(Duration::from_millis(100));
            // What `retire` does while it holds the lock.
            entry.reaper_state.store(REAPER_RETIRED, Ordering::Release);
            drop(held);
            registering.join().unwrap();
        });

        assert!(svc.reaper.leader.lock().unwrap().is_empty());
        assert_eq!(entry.reaper_state.load(Ordering::Acquire), REAPER_RETIRED);
    }

    /// An expiry popped for one entry must not delete another entry that holds the same object
    /// id by then (a restore to an older snapshot issues ids again).
    #[test]
    fn a_standalone_expiry_for_a_replaced_entry_leaves_the_object_that_has_its_id() {
        let svc = DataService::in_memory();
        let oid = svc
            .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q"))
            .unwrap()
            .object_id;
        let key = svc.catalog.read().unwrap().by_id[&oid].reaper_key;
        svc.reaper
            .standalone
            .lock()
            .unwrap()
            .insert((0, oid, key + 1));

        svc.tick_reaper();

        assert!(svc.reaper.standalone.lock().unwrap().is_empty());
        let cat = svc.catalog.read().unwrap();
        assert!(cat.by_id.contains_key(&oid));
        assert_eq!(cat.get_by_name("ns", "q"), Some(oid));
    }

    fn grant_at(job_id: JobId, incarnation: u64, epoch: u64) -> DataGrant {
        DataGrant {
            kid: 1,
            job_id,
            incarnation,
            attempt: rvisor_protocol::Attempt(1),
            epoch: rvisor_protocol::PlacementEpoch(epoch),
            worker_id: 1,
            not_after_unix_ms: u64::MAX,
            ephemeral_kinds: 0,
            audience: "a".into(),
            namespace: "ns".into(),
            holder: "spiffe://t/region/r/worker/w".into(),
            entries: Vec::new(),
        }
    }

    #[test]
    fn a_fence_raised_without_a_session_is_in_the_snapshot_with_its_incarnation() {
        let svc = DataService::open(
            DataServiceConfig {
                time_durable_writes: true,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap();
        let job = JobId::new(1, 7);
        svc.admit_grant(grant_at(job, 2, 1)).expect("admit");
        let fence = JobFence {
            incarnation: 2,
            epoch: 1,
        };
        assert_eq!(svc.highest_fence(job), Some(fence));
        assert_eq!(svc.durable_timing().commits, 1);
        // The same pair again, as on a placement's second connection, commits nothing.
        svc.admit_grant(grant_at(job, 2, 1)).expect("the same pair");
        assert_eq!(svc.durable_timing().commits, 1);

        let encoded = svc.encode_snapshot(5, LeaderTerm(1)).expect("encode");
        assert_eq!(svc.estimated_snapshot_bytes(), encoded.len());
        let restored = DataService::in_memory();
        restored.restore_snapshot(&encoded).expect("restore");
        assert_eq!(restored.highest_fence(job), Some(fence));
        assert_eq!(restored.highest_fence(JobId::new(1, 8)), None);
    }

    /// A member that installs a snapshot learns of a raise it never applied as a log entry.
    #[test]
    fn a_restored_snapshot_with_a_higher_fence_stops_a_handle_admitted_before_it() {
        let job = JobId::new(1, 7);
        let ahead = DataService::in_memory();
        ahead.admit_grant(grant_at(job, 1, 2)).expect("admit");
        let encoded = ahead.encode_snapshot(5, LeaderTerm(1)).expect("encode");

        let svc = DataService::in_memory();
        let handle = svc.admit_grant(grant_at(job, 1, 1)).expect("admit");
        let other = svc
            .admit_grant(grant_at(JobId::new(1, 8), 1, 1))
            .expect("admit");
        svc.check_grant_fence(&handle).expect("at the fence");

        svc.restore_snapshot(&encoded).expect("restore");
        let err = svc.check_grant_fence(&handle).unwrap_err();
        assert!(matches!(err, DataError::FencingTokenStale(_)), "{err:?}");
        svc.check_grant_fence(&other)
            .expect("the snapshot has no fence for this job");
        assert_eq!(
            svc.grant_refusals(),
            GrantRefusals {
                expired: 0,
                fenced: 1
            }
        );
    }

    #[test]
    fn grant_refuses_outbound_create_before_installing_a_proxy() {
        let home = Arc::new(DataService::in_memory());
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&home))
            .unwrap()
            .spawn();
        let home_region = &home.config().region_name;
        let proxy = DataService::open(
            DataServiceConfig {
                region_name: "proxy".into(),
                remote_regions: HashMap::from([(
                    home_region.clone(),
                    server.bound_addr().to_string(),
                )]),
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap();
        let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "ns", "c");
        req.consistency = Consistency::Global;
        req.home_region = home_region.clone();
        let grant = JobGrant::new(grant_at(JobId::new(1, 7), 1, 1));
        let _caller = JobCallerGuard::enter(Caller::Job(&grant));
        let err = proxy.create_or_open_internal(req).unwrap_err();
        assert!(
            matches!(&err, DataError::Unauthorized(msg) if msg.contains(home_region)),
            "{err:?}"
        );
        for svc in [&*home, &proxy] {
            assert_eq!(svc.catalog.read().unwrap().get_by_name("ns", "c"), None);
        }
    }

    #[test]
    fn a_grant_ending_during_a_blob_read_preserves_the_message_cursor_and_dict_value() {
        let clock = Arc::new(crate::ManualClock::new(10));
        let svc = DataService::open(
            DataServiceConfig {
                blob_spill_threshold: 1,
                ..Default::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            crate::test_support::advancing_blob_store(&clock, 1),
            clock.clone(),
        )
        .unwrap();
        let mut grant = grant_at(JobId::new(0, 5), 1, 1);
        grant.not_after_unix_ms = 10;
        let grant = svc.admit_grant(grant).unwrap();
        let check = svc.mutation_check(Caller::Job(&grant));
        let spilled = svc.spiller.store_slice(b"original").unwrap();
        let mut out = BinWriter::new();
        for auto_ack in [false, true] {
            clock.set_ms(10);
            let queue = QueueObject::new(false, 0, 0);
            queue.put_batch(vec![spilled.clone()], 0, clock.as_ref());
            let err = queue
                .get_into_writer_checked(
                    check,
                    "stale",
                    1,
                    0,
                    3_600_000,
                    auto_ack,
                    clock.as_ref(),
                    &svc.spiller,
                    &svc.shutdown,
                    None,
                    &mut out,
                )
                .unwrap_err();
            assert!(matches!(err, DataError::Unauthorized(_)));
            assert_eq!(queue.stats(clock.now_ms()).queued, 1);
            assert_eq!(queue.stats(clock.now_ms()).in_flight, 0);
        }
        let ring = RingObject::new(10, 1024);
        ring.append_batch(vec![spilled.clone()]);
        for reader in ["reader", ""] {
            clock.set_ms(10);
            assert!(matches!(
                ring.fetch_into_writer_checked(
                    check,
                    reader,
                    0,
                    1,
                    0,
                    0,
                    &svc.spiller,
                    &svc.shutdown,
                    None,
                    &mut out
                ),
                Err(DataError::Unauthorized(_))
            ));
        }
        let read = ring
            .fetch("reader", u64::MAX, 1, 0, 0, &svc.spiller, &svc.shutdown)
            .unwrap();
        assert_eq!(read.items[0].payload, b"original");
        clock.set_ms(10);
        let dict = DictObject::new(Consistency::Regional, 1);
        dict.put_batch(vec![(b"k".to_vec(), spilled)], 10);
        assert!(matches!(
            dict.cas_with_stored_checked(
                check,
                b"k".to_vec(),
                Some(b"original"),
                None,
                None,
                10,
                &svc.spiller
            ),
            Err(DataError::Unauthorized(_))
        ));
        assert_eq!(dict.len(), 1);
        assert_eq!(svc.grant_refusals().expired, 5);
    }

    /// The clock crosses expiry either at object lookup or after lookup, at the unlogged change.
    /// DataService is driven directly so no listener or reaper samples this clock.
    #[test]
    fn unlogged_object_changes_check_the_grant_after_lookup() {
        struct ClockAtLookup(AtomicUsize);
        impl Clock for ClockAtLookup {
            fn now_ms(&self) -> u64 {
                if self.0.fetch_add(1, Ordering::Relaxed) < 2 {
                    1
                } else {
                    2
                }
            }
        }
        use Opcode::*;
        let clock = Arc::new(ClockAtLookup(AtomicUsize::new(0)));
        let svc = DataService::open(
            DataServiceConfig::default(),
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            clock.clone(),
        )
        .unwrap();
        svc.start_serving().unwrap();
        let mut missed = Vec::new();
        for (kind, ops) in [
            (ObjectKind::Ring, &[RingAppend, RingFetch, RingSeek][..]),
            (
                ObjectKind::Queue,
                &[QueuePut, QueueGet, QueueAck, QueueNack],
            ),
            (
                ObjectKind::Dict,
                &[
                    DictPut,
                    DictDelete,
                    DictCas,
                    DictTx,
                    DictClear,
                    DictLen,
                    DeleteObject,
                ],
            ),
            (ObjectKind::Counter, &[CounterAdd, CounterSet, CounterCas]),
        ] {
            let id = svc
                .create_or_open_internal(CreateOrOpenReq::ephemeral(kind, "ns", 0))
                .unwrap()
                .object_id;
            let mut grant = grant_at(JobId::new(0, 5), 1, 1);
            grant.not_after_unix_ms = 1;
            grant.entries.push(rvisor_protocol::DataGrantEntry::new(
                id,
                kind as u8,
                rvisor_protocol::DATA_GRANT_OP_READ
                    | rvisor_protocol::DATA_GRANT_OP_WRITE
                    | rvisor_protocol::DATA_GRANT_OP_DELETE,
            ));
            let grant = svc.admit_grant(grant).unwrap();
            for &op in ops {
                let mut frame = BinWriter::new();
                frame.write_u64(id);
                match op {
                    RingAppend | QueuePut | DictPut => {
                        if op == QueuePut {
                            frame.write_u64(0);
                        }
                        frame.write_u32(1);
                        if op == DictPut {
                            frame.write_bytes(b"k");
                        }
                        frame.write_bytes(b"value");
                    }
                    RingFetch | RingSeek => {
                        frame.write_str("reader");
                        frame.write_u64(0);
                        if op == RingFetch {
                            for value in [1, 0, 0] {
                                frame.write_u32(value);
                            }
                        }
                    }
                    QueueGet => {
                        frame.write_str("consumer");
                        frame.write_u32(1);
                        frame.write_u32(0);
                        frame.write_u64(0);
                        frame.write_u8(1);
                    }
                    QueueAck | QueueNack => {
                        frame.write_u32(1);
                        frame.write_u64(1);
                    }
                    DictDelete => {
                        frame.write_u32(1);
                        frame.write_bytes(b"k");
                    }
                    DictCas => {
                        frame.write_bytes(b"k");
                        frame.write_opt_bytes(None);
                        frame.write_opt_bytes(Some(b"new"));
                    }
                    DictTx => {
                        frame.write_u32(0);
                        frame.write_u32(1);
                        frame.write_u8(1);
                        frame.write_bytes(b"k");
                        frame.write_bytes(b"v");
                    }
                    DictClear | DictLen | DeleteObject => {}
                    CounterAdd | CounterSet => frame.write_i64(1),
                    CounterCas => {
                        frame.write_i64(0);
                        frame.write_i64(1);
                    }
                    _ => unreachable!(),
                }
                for already_read in [0, 1] {
                    if op == DictLen && already_read == 0 {
                        continue; // A pure read has no mutation check.
                    }
                    let before = svc.grant_refusals().expired;
                    clock.0.store(already_read, Ordering::Relaxed);
                    let (result, _) = svc.dispatch_frame_for_caller(
                        1,
                        Caller::Job(&grant),
                        op,
                        FLAG_GRANT,
                        1,
                        frame.as_slice().to_vec(),
                        &mut BinWriter::new(),
                    );
                    if !matches!(result, Err(DataError::Unauthorized(_)))
                        || svc.grant_refusals().expired != before + 1
                    {
                        missed.push((op, already_read, result));
                    }
                }
            }
        }
        assert!(missed.is_empty(), "{missed:?}");
    }

    #[test]
    fn serial_and_pipelined_wal_handoffs_refuse_a_superseded_caller() {
        let svc = DataService::in_memory();
        let oid = svc
            .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "c"))
            .unwrap()
            .object_id;
        let entry = svc.lookup_object_unchecked(oid).unwrap();
        let job = JobId::new(4, 8);
        let low = svc.admit_grant(grant_at(job, 1, 1)).unwrap();
        svc.admit_grant(grant_at(job, 1, 2)).unwrap();
        let before = svc.log.last_index();
        let _caller = JobCallerGuard::enter(Caller::Job(&low));
        assert!(matches!(
            svc.commit_wal_bytes(&[WAL_CMD_COUNTER_ADD]),
            Err(DataError::FencingTokenStale(_))
        ));
        assert!(matches!(
            svc.commit_ordered_durable(&entry, &[WAL_CMD_COUNTER_ADD], || ()),
            Err(DataError::FencingTokenStale(_))
        ));
        assert_eq!(svc.log.last_index(), before);
        assert_eq!(svc.grant_refusals().fenced, 2);
    }

    #[test]
    fn grant_cancel_stream_only_reaches_waiters_on_its_own_connection() {
        let svc = DataService::in_memory();
        let job = JobId::new(2, 9);
        let low = svc.admit_grant(grant_at(job, 1, 1)).unwrap();
        let current = svc.admit_grant(grant_at(job, 1, 2)).unwrap();
        let waiter = svc.register_stream_cancel(42, 7).unwrap();
        let cancel = |conn, grant: &JobGrant| {
            let mut out = BinWriter::new();
            svc.dispatch_frame_for_caller(
                conn,
                Caller::Job(grant),
                Opcode::CancelStream,
                FLAG_GRANT,
                1,
                7u64.to_le_bytes().to_vec(),
                &mut out,
            )
            .0?;
            Ok(out.into_vec())
        };
        assert!(matches!(
            cancel(42, &low),
            Err(DataError::FencingTokenStale(_))
        ));
        assert_eq!(cancel(41, &current).unwrap(), [0]);
        assert!(!waiter.flag.load(Ordering::Acquire));
        assert_eq!(cancel(42, &current).unwrap(), [1]);
        assert!(waiter.flag.load(Ordering::Acquire));
    }

    thread_local! {
        static BEFORE_SAMPLE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = Default::default();
    }

    pub(super) fn before_grant_counter_sample() {
        if let Some(callback) = BEFORE_SAMPLE.take() {
            callback();
        }
    }

    #[test]
    fn replay_cannot_pair_an_old_grant_with_the_new_counter() {
        let svc = DataService::in_memory();
        let job = JobId::new(4, 8);
        svc.admit_grant(grant_at(job, 1, 1)).unwrap();
        let (start, compare) = std::sync::mpsc::channel();
        let (applied, sample) = std::sync::mpsc::channel();
        let handle = std::thread::scope(|scope| {
            let svc = &svc;
            scope.spawn(move || {
                compare.recv_timeout(Duration::from_secs(5)).unwrap();
                let mut w = BinWriter::new();
                w.write_u8(WAL_CMD_FENCE_RAISE);
                w.write_u16(job.shard);
                for value in [job.sequence, 1, 2, 100] {
                    w.write_u64(value);
                }
                svc.apply_wal_command(w.as_slice(), None, SessionReplayMode::Strict)
                    .unwrap();
                let _ = applied.send(());
            });
            BEFORE_SAMPLE.set(Some(Box::new(move || {
                start.send(()).unwrap();
                // With admission holding the job lock, replay completes only after the sample.
                let _ = sample.recv_timeout(Duration::from_millis(250));
            })));
            svc.admit_grant(grant_at(job, 1, 1)).unwrap()
        });
        assert_eq!(svc.highest_fence(job).unwrap().epoch, 2);
        for _ in 0..2 {
            assert!(matches!(
                svc.check_grant_fence(&handle),
                Err(DataError::FencingTokenStale(_))
            ));
        }
    }

    #[test]
    fn a_checked_counter_add_cannot_be_ordered_after_the_raise() {
        thread_local! { static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
        struct PausingClock(
            std::sync::mpsc::SyncSender<()>,
            Mutex<std::sync::mpsc::Receiver<()>>,
        );
        impl Clock for PausingClock {
            fn now_ms(&self) -> u64 {
                if std::thread::current().name() == Some("old-counter-writer") {
                    let n = READS.with(|c| {
                        let n = c.get() + 1;
                        c.set(n);
                        n
                    });
                    if n == 2 {
                        self.0.send(()).unwrap();
                        self.1
                            .lock()
                            .unwrap()
                            .recv_timeout(std::time::Duration::from_secs(5))
                            .unwrap();
                    }
                }
                100
            }
        }
        let (pause, paused) = std::sync::mpsc::sync_channel(1);
        let (resume, go) = std::sync::mpsc::channel();
        let log = Arc::new(LocalWalDataLog::in_memory());
        let svc = DataService::open(
            DataServiceConfig::default(),
            log.clone(),
            Arc::new(MemoryStore::new()),
            Arc::new(PausingClock(pause, Mutex::new(go))),
        )
        .unwrap();
        svc.start_serving().unwrap();
        let oid = svc
            .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "c"))
            .unwrap()
            .object_id;
        svc.ensure_object_logged(&svc.lookup_object_unchecked(oid).unwrap())
            .unwrap();
        let job = JobId::new(4, 8);
        let mut g = grant_at(job, 1, 1);
        g.entries.push(rvisor_protocol::DataGrantEntry::new(
            oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_WRITE,
        ));
        let low = svc.admit_grant(g).unwrap();
        std::thread::scope(|scope| {
            let svc = &svc;
            let w = std::thread::Builder::new()
                .name("old-counter-writer".into())
                .spawn_scoped(scope, move || {
                    let mut body = BinWriter::new();
                    body.write_u64(oid);
                    body.write_i64(7);
                    let mut out = BinWriter::new();
                    svc.dispatch_frame_for_caller(
                        1,
                        Caller::Job(&low),
                        Opcode::CounterAdd,
                        FLAG_GRANT | FLAG_DURABLE,
                        1,
                        body.as_slice().to_vec(),
                        &mut out,
                    )
                    .0
                })
                .unwrap();
            paused
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            let mut newer = grant_at(job, 1, 2);
            newer.entries.push(rvisor_protocol::DataGrantEntry::new(
                oid,
                ObjectKind::Counter as u8,
                rvisor_protocol::DATA_GRANT_OP_READ,
            ));
            let newer = svc.admit_grant(newer).unwrap();
            let read = || {
                let mut out = BinWriter::new();
                svc.dispatch_frame_for_caller(
                    2,
                    Caller::Job(&newer),
                    Opcode::CounterGet,
                    FLAG_GRANT,
                    1,
                    oid.to_le_bytes().to_vec(),
                    &mut out,
                )
                .0
                .unwrap();
                BinReader::new(out.as_slice()).read_i64().unwrap()
            };
            let first = read();
            let before = log.last_index();
            resume.send(()).unwrap();
            let result = w.join().unwrap();
            assert_eq!(first, 0);
            assert_eq!(read(), 0);
            assert_eq!(log.last_index(), before);
            assert!(matches!(result, Err(DataError::FencingTokenStale(_))));
        });
    }

    #[test]
    fn sweep_keeps_live_cells_and_recreates_dead_ones() {
        let svc = DataService::in_memory();
        let live_job = JobId::new(0, 0);
        let dead_job = JobId::new(0, 1);
        let live = svc.admit_grant(grant_at(live_job, 1, 1)).unwrap();
        for j in 1..=1024 {
            svc.admit_grant(grant_at(JobId::new(0, j), 1, 1)).unwrap();
        }
        let cells = svc.grant_fences.lock().unwrap();
        assert!(cells.contains_key(&live_job));
        assert!(!cells.contains_key(&dead_job));
        drop(cells);
        let from_new_cell = svc.admit_grant(grant_at(dead_job, 1, 1)).unwrap();
        for job in [live_job, dead_job] {
            svc.admit_grant(grant_at(job, 2, 0)).unwrap();
        }
        for h in [live, from_new_cell] {
            assert!(matches!(
                svc.check_grant_fence(&h),
                Err(DataError::FencingTokenStale(_))
            ));
        }
    }

    #[test]
    fn old_wire_wal_snapshot_and_wrong_lengths_are_refused() {
        let svc = DataService::in_memory();
        let job = JobId::new(1, 7);
        let mut old = BinWriter::new();
        old.write_u64(1000);
        old.write_u32(1);
        old.write_u64(7);
        old.write_u64(9);
        assert!(
            svc.handle_session_open_fenced(old.as_slice(), &mut BinWriter::new())
                .is_err()
        );
        let mut wal = BinWriter::new();
        wal.write_u8(WAL_CMD_SESSION_OPEN_FENCED);
        for x in [1, 1000, 1100] {
            wal.write_u64(x);
        }
        wal.write_u16(1);
        wal.write_u64(7);
        wal.write_u64(9);
        wal.write_u64(100);
        assert!(
            svc.apply_wal_command(wal.as_slice(), None, SessionReplayMode::Strict)
                .is_err()
        );
        let mut raise = BinWriter::new();
        raise.write_u8(WAL_CMD_FENCE_RAISE);
        raise.write_u16(1);
        for x in [7, 1, 9, 100] {
            raise.write_u64(x);
        }
        for n in 0..raise.as_slice().len() {
            assert!(
                svc.apply_wal_command(&raise.as_slice()[..n], None, SessionReplayMode::Strict)
                    .is_err(),
                "prefix {n}"
            );
        }
        raise.write_u8(0);
        assert!(
            svc.apply_wal_command(raise.as_slice(), None, SessionReplayMode::Strict)
                .is_err()
        );
        assert_eq!(svc.highest_fence(job), None);
        let mut snap = svc.encode_snapshot(0, LeaderTerm(1)).unwrap();
        snap[4..6].copy_from_slice(&3u16.to_le_bytes());
        let end = snap.len() - 4;
        let crc = crc32c(&snap[..end]);
        snap[end..].copy_from_slice(&crc.to_le_bytes());
        assert!(
            matches!(svc.restore_snapshot(&snap), Err(DataError::InvalidFrame(s)) if s.contains("unsupported data snapshot version"))
        );
    }

    #[test]
    fn dispatch_durable_burst_refused_before_start_serving() {
        let svc = DataService::open(
            DataServiceConfig::default(),
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap();
        let mut add = BinWriter::with_capacity(16);
        add.write_u64(1);
        add.write_i64(1);
        let payload = add.into_vec();
        let hdr = FrameHeader::request(Opcode::CounterAdd, FLAG_DURABLE, 1, payload.len() as u32);
        let mut frames = vec![BufferedBurstFrame { hdr, payload }];
        let mut results = Vec::new();
        svc.dispatch_durable_burst(0, Caller::None, &mut frames, &mut results);
        assert_eq!(results.len(), 1);
        assert!(
            matches!(results[0].1, Err(DataError::InternalError(_))),
            "dispatch_durable_burst before start_serving must be refused, got: {:?}",
            results[0].1
        );
    }

    #[test]
    fn remove_session_objects_skips_reused_object_id() {
        let svc = DataService::open(
            DataServiceConfig::default(),
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(crate::ManualClock::new(1_000)),
        )
        .unwrap();
        svc.start_serving().unwrap();

        let (s1, s2) = {
            let mut sessions = svc.sessions.lock().unwrap();
            let (s1, _) = sessions.open(60_000, "s1".into(), 1_000);
            let (s2, _) = sessions.open(60_000, "s2".into(), 1_000);
            (s1, s2)
        };
        let named_oid = svc
            .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "keep"))
            .unwrap()
            .object_id;
        let s2_oid = svc
            .create_or_open_internal(CreateOrOpenReq::ephemeral(ObjectKind::Counter, "ns", s2))
            .unwrap()
            .object_id;

        // Simulate stale session s1 still referencing object IDs now owned by a named object and s2.
        {
            let mut sessions = svc.sessions.lock().unwrap();
            sessions.attach_ephemeral(s1, named_oid, 1_000).unwrap();
            sessions.attach_ephemeral(s1, s2_oid, 1_000).unwrap();
        }

        let removed = svc.remove_session_objects(s1);
        assert!(
            removed.is_empty(),
            "stale session close must not unlink objects owned by another object/session"
        );
        assert!(svc.lookup_object_unchecked(named_oid).is_ok());
        assert!(svc.lookup_object_unchecked(s2_oid).is_ok());
    }
}
