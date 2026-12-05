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
use rvisor_infra_svid::{DataGrantError, DataGrantVerifier, SvidRoleKind};
use rvisor_protocol::{DataGrant, JobId, LeaderTerm};

use crate::auth::{
    Caller, FenceCell, GrantRule, JobGrant, authorize, authorize_blob_roots, authorize_open_object,
    authorize_reserved_object, authorize_reserved_write, authorize_session_op, authorize_sync,
    can_read_reserved, grant_rule, is_reserved_namespace, is_scheduler_billing_quota_target,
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
    FrameHeader, KNOWN_OBJ_FLAGS_MASK, LockMode, MAX_BLOB_ROOTS_PAGE, MAX_DATA_FRAME_LEN,
    MAX_OBJECT_SCAN_EXAMINED, MAX_OBJECT_SCAN_LIMIT, MAX_SINGLE_ITEM_PAYLOAD_LEN,
    OBJ_FLAG_ENCRYPTED, OBJ_FLAG_SINGLE_READER, ObjectKind, Opcode, negotiate_data_version,
};
use crate::queue::{FrozenQueue, QueueObject};
use crate::raft_log::{DataRaftStateMachine, RaftDataLog, Stopped};
use crate::replication::{
    DEFAULT_BLACKOUT_FAILURE_THRESHOLD, RegionHealth, RemoteRegionPool, is_connectivity_error,
};
use crate::ring::{AsyncRingWaiter, FrozenRing, MAX_LONG_POLL_WAIT_MS, RingObject};
use crate::sealed::{ENVELOPE_OVERHEAD, KeyRing, build_entry_aad, seal, unseal};
use crate::util::{
    Clock, FastBuildHasher, SystemClock, crc32c, generate_capability_token, generate_server_id,
};

mod apply;
mod burst;
mod catalog;
mod commit;
mod counter;
mod ctx;
mod debit;
mod dict;
mod dispatch;
mod entry;
mod future;
mod grants;
mod lock;
mod queue;
mod reaper;
mod replay;
mod replication;
mod ring;
mod sessions;
mod snapshot;

pub(crate) use burst::BufferedBurstFrame;
pub(crate) use ctx::MutationCheck;
pub(crate) use dispatch::TryRingFetch;
pub use grants::GrantRefusals;
pub use reaper::ReaperCoverageReport;
pub use snapshot::FrozenDataSnapshot;

#[cfg(test)]
use apply::ApplySlotStatus;
use apply::{
    ApplyQueues, ApplyReservation, DurableApplyQueue, OwnedAckPin, OwnedExpireFlushGuard,
    OwnedFastPathPin, PipelinedEnqueue, PipelinedWalPayload, SyncSendOutcome, apply_or_abort,
};
use burst::StoredBatchWithWire;
#[cfg(test)]
use burst::{BurstOpAction, PreparedBurstItem};
use counter::encode_counter_add_wal;
use ctx::{JobCallerInfo, RequestCtx};
use debit::decode_dict_debit_wal;
use dispatch::{is_replicated_mutating_opcode, is_replicated_read_opcode};
use entry::{
    CatalogState, DurableGate, ObjectEntry, PrimitiveBody, Retirement, build_primitive_body,
    encode_wal_create_object,
};
use grants::GrantCheck;
use queue::{
    MAX_QUEUE_EXPIRE_WAL_BATCH, ParsedQueuePut, encode_queue_expire_seqs_wal,
    parse_queue_put_payload, piggyback_expiry_limit, queue_wal_with_expiry,
};
#[cfg(test)]
use reaper::REAPER_RETIRED;
use reaper::{NEXT_REAPER_KEY, REAPER_IDLE, REAPER_REGISTERED, ReaperMap, ReaperRegistry};
#[cfg(test)]
use snapshot::{effective_raft_compact_bytes, effective_raft_snapshot_ceiling};

const DATA_SNAPSHOT_MAGIC: [u8; 4] = *b"RVDS";
/// v6 unifies replicated `epoch`, per-entry `expires_at_ms`, and the bounded FIFO `DictDebit`
/// idempotency dedup log in each dict snapshot body.
/// Older versions are refused.
const DATA_SNAPSHOT_VERSION: u16 = 6;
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
const WAL_CMD_DICT_DEBIT: u8 = 30;
const WAL_CMD_DICT_SWEEP_EXPIRED: u8 = 31;

/// Number of session IDs reserved per `WAL_CMD_SESSION_ID_FLOOR` record on a local WAL.
const LOCAL_SESSION_ID_FLOOR_STRIDE: u64 = 1 << 20;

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
    /// Optional master encryption key ring enabling `OBJ_FLAG_ENCRYPTED` at-rest envelope
    /// encryption for `Dict` objects (`#2896`, `#1555`). When `None`, creating or operating on an
    /// encrypted dict fails closed with `InvalidArgument`.
    pub encryption_key_ring: Option<Arc<RwLock<KeyRing>>>,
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
            encryption_key_ring: None,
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
            let mut ctx = RequestCtx::default();
            while let Some(&id) = base.unattached.iter().next() {
                if let Ok(entry) = self.lookup_object_unchecked(id) {
                    self.delete_local_session_object(&mut ctx, &entry)?;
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
            .lookup_object_kind(
                &RequestCtx::default(),
                Caller::None,
                object_id,
                ObjectKind::Dict,
                Opcode::DictScan,
            )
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
            | Opcode::GrantPresent
            | Opcode::GrantPresentForwarded
            // A page may build an index and read spilled bodies from the blob store, or long-poll.
            | Opcode::QueuePeek
            | Opcode::DictScan
            | Opcode::DictChanges => return true,
            // Their payloads do not start with an object id.
            Opcode::Hello
            | Opcode::Ping
            | Opcode::OpenSession
            | Opcode::HeartbeatSession
            | Opcode::OpenObject
            | Opcode::ObjectScan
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
            ) && !(entry.meta.encrypted && opcode == Opcode::DictGet);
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
                    | Opcode::DictDebit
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

    pub fn durable_timing(&self) -> DurableTiming {
        let t = &self.durable_timing;
        DurableTiming {
            gate_waits: t.gate_waits.load(Ordering::Relaxed),
            gate_wait_ns: t.gate_wait_ns.load(Ordering::Relaxed),
            commits: t.commits.load(Ordering::Relaxed),
            commit_ns: t.commit_ns.load(Ordering::Relaxed),
        }
    }

    /// Enable or disable per-connection handle caching for cross-region `GrantPresentForwarded`
    /// calls on this service's remote region pool (enabled by default).
    pub fn set_forwarded_grant_cache(&self, enabled: bool) {
        self.remote_regions.set_forwarded_grant_cache(enabled);
    }
}

#[cfg(test)]
#[path = "../../tests/schedules/abandoned.rs"]
mod abandoned;

#[cfg(test)]
#[path = "../../tests/schedules/parked_export.rs"]
pub(crate) mod parked_export;

#[cfg(test)]
#[path = "../../tests/schedules/export_boundary.rs"]
mod export_boundary;

#[cfg(test)]
#[path = "../../tests/schedules/zero_wait.rs"]
mod zero_wait;

#[cfg(test)]
mod tests;
