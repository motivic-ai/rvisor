//! Replicated log abstraction ([`VolumeLog`]) and durable local WAL ([`LocalWalVolumeLog`]).
//!
//! The volume state machine appends every mutation through [`VolumeLog`], allowing it to run
//! standalone on [`LocalWalVolumeLog`] today and plug directly onto `rvisor-infra-log`'s
//! replicated Raft group without changing state-machine logic.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use rvisor_infra_log::raft::{NodeId, RaftError, RaftNode, ReplicatedLog, StateMachine};
use rvisor_protocol::LeaderTerm;

use crate::error::VolumeError;
use crate::raft_sm::{VolumeRaftFatalHandle, VolumeRaftStateMachine};

type SnapshotProvider = Arc<dyn Fn() -> Result<Option<(u64, Vec<u8>)>, VolumeError> + Send + Sync>;
type CompactedIndexProvider = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Binary magic bytes at the start of a local volume WAL file (`"RVVW"`).
pub const WAL_MAGIC: [u8; 4] = rvisor_protocol::magic::VOLUME_WAL_MAGIC;

/// Current binary WAL file format version.
pub const WAL_VERSION: u16 = 1;

/// Fixed 12-byte WAL file header size.
const WAL_FILE_HEADER_LEN: usize = 12;

/// Fixed 25-byte per-record header size:
/// `kind (1) + index (8) + term (8) + payload_len (4) + crc32c (4)`.
const WAL_RECORD_HEADER_LEN: usize = 25;

/// Maximum permitted single WAL record payload size (32 MiB).
const MAX_WAL_RECORD_PAYLOAD: usize = 32 * 1024 * 1024;

const REC_KIND_ENTRY: u8 = 1;
const REC_KIND_TERM_ADVANCE: u8 = 2;
const REC_KIND_COMPACT_MARKER: u8 = 3;

/// Single committed entry in a [`VolumeLog`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogEntry {
    /// Strictly increasing 1-based log index.
    pub index: u64,
    /// Leader term under which this entry was appended.
    pub term: LeaderTerm,
    /// Opaque serialized state-machine command bytes.
    pub payload: Vec<u8>,
}

/// Abstract append-only replicated log consumed by the volume metadata service.
pub trait VolumeLog: Send + Sync {
    /// Append `payload` at the next log index under the current leader term and return its index.
    fn append(&self, payload: &[u8]) -> Result<u64, VolumeError>;

    /// Return all retained entries with `entry.index >= from_index` in ascending index order.
    fn replay_from(&self, from_index: u64) -> Result<Vec<LogEntry>, VolumeError>;

    /// Return the current consensus leader term.
    fn leader_term(&self) -> LeaderTerm;

    /// Advance the leader term monotonically (for leader-change and grace-timer tests).
    ///
    /// Production consensus-backed [`VolumeLog`] implementations (e.g. `rvisor-infra-log` Raft
    /// groups) advance terms strictly through leader election and may rely on this default no-op.
    fn advance_term_for_test(&self) -> LeaderTerm {
        self.leader_term()
    }

    /// Discard retained log entries with `index <= up_to_index` while preserving the last index
    /// and current leader term.
    fn compact_up_to(&self, up_to_index: u64) -> Result<(), VolumeError>;

    /// Return the highest log index ever appended (`0` if empty).
    fn last_index(&self) -> u64;

    /// Optional canonical `RVVR` state-machine snapshot `(applied_index, bytes)` covering all
    /// committed entries `<= applied_index`.
    ///
    /// Returns `Ok(None)` for uncompacted local WALs or stateless `NoopStateMachine` logs;
    /// stateful [`RaftVolumeLog::from_node`] instances return their latest state-machine snapshot
    /// so [`crate::VolumeService::open`] and [`crate::VolumeService::sync_from_log`] recover
    /// seamlessly across Raft log compaction and `InstallSnapshot` catch-up.
    fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, VolumeError> {
        Ok(None)
    }

    /// Highest log index compacted out of the retained log (`0` if never compacted).
    ///
    /// Monotonically non-decreasing. Checked after [`Self::replay_from`] by
    /// [`crate::VolumeService::open`] and [`crate::VolumeService::sync_from_log`] so a
    /// concurrent compaction cannot silently create a gap between `state_snapshot()` and
    /// `replay_from()`.
    fn compacted_up_to(&self) -> u64 {
        0
    }

    /// Confirm this node is currently the authoritative leader and return the minimum committed
    /// log index that must be reflected in [`crate::VolumeService`] state before serving a
    /// request.
    ///
    /// Single-node logs use the default (`Ok(0)`). Replicated [`RaftVolumeLog`] instances check
    /// the leader lease fast-path (`has_lease`) or run a linearizable Raft `read_index()`,
    /// rejecting followers immediately with [`VolumeError::NotLeader`].
    fn ensure_leader_committed_index(&self) -> Result<u64, VolumeError> {
        Ok(0)
    }

    /// Lock-free leadership/progress hint `(is_leader, leader_term, last_index)` for replicated
    /// logs, or `None` for single-node logs.
    ///
    /// Allows [`crate::VolumeService`] to avoid an extra `ReadIndex` network round-trip on
    /// steady-state leader mutations while still catching leadership changes and lag before
    /// touching in-memory state.
    fn leader_status_hint(&self) -> Option<(bool, LeaderTerm, u64)> {
        None
    }

    /// Return any fatal state-machine error (such as an undecodable committed Raft log record)
    /// that requires the volume service and server to stop serving immediately.
    fn fatal_error(&self) -> Option<String> {
        None
    }
}

/// Consensus-backed [`VolumeLog`] adapter bridging any [`rvisor_infra_log::raft::ReplicatedLog`]
/// (e.g. a 3- or 5-node `RaftNode<VolumeRaftStateMachine>` or `RaftNode<NoopStateMachine>` cluster)
/// directly into [`crate::VolumeService`].
///
/// Maps `RaftError::NotLeader` / `StaleLeaderTerm` into [`VolumeError::NotLeader`] (wire code `27`)
/// so volume clients and relays can redirect or retry against the current consensus leader.
///
/// # Failover & Compaction Notes
/// - **Leader failover:** After a replica wins election, callers MUST complete
///   `self.read_index()` (committing the new leader's Raft `Noop` barrier) before opening
///   [`crate::VolumeService`] / calling [`crate::VolumeService::sync_from_log`] so `commit_index`
///   and `applied_index` reflect all committed entries from prior terms.
/// - **Stateful Raft compaction & `InstallSnapshot`:** Construct via [`Self::from_node`] over
///   `Arc<RaftNode<VolumeRaftStateMachine>>` so `compact_up_to` encodes CRC32C-verified `RVVR`
///   snapshots off the Raft actor thread (`begin_async_snapshot`), lagging followers recover via
///   `InstallSnapshot`, and [`crate::VolumeService::open`] restores the compacted snapshot plus
///   any trailing log entries automatically.
/// - **Stateless `NoopStateMachine` fallback:** [`Self::new`] continues to accept any
///   `ReplicatedLog` (such as `RaftNode<NoopStateMachine>`); when stateless, `compact_up_to`
///   truncates entries without encoding a `VolumeService` snapshot.
pub struct RaftVolumeLog<L: ReplicatedLog + ?Sized> {
    log: Arc<L>,
    peer_addrs: Arc<RwLock<HashMap<NodeId, String>>>,
    snapshot_provider: Option<SnapshotProvider>,
    compacted_provider: Option<CompactedIndexProvider>,
    fatal_handle: Option<VolumeRaftFatalHandle>,
}

impl<L: ReplicatedLog + ?Sized> Clone for RaftVolumeLog<L> {
    fn clone(&self) -> Self {
        Self {
            log: Arc::clone(&self.log),
            peer_addrs: Arc::clone(&self.peer_addrs),
            snapshot_provider: self.snapshot_provider.as_ref().map(Arc::clone),
            compacted_provider: self.compacted_provider.as_ref().map(Arc::clone),
            fatal_handle: self.fatal_handle.clone(),
        }
    }
}

impl<L: ReplicatedLog + ?Sized> std::fmt::Debug for RaftVolumeLog<L> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RaftVolumeLog")
            .field("node_id", &self.log.node_id())
            .field("is_leader", &self.log.is_leader())
            .field("leader_id", &self.log.leader_id())
            .field("leader_term", &self.log.leader_term())
            .field("last_index", &self.log.last_index())
            .field("has_snapshot_provider", &self.snapshot_provider.is_some())
            .field(
                "has_fatal_error",
                &self
                    .fatal_handle
                    .as_ref()
                    .is_some_and(VolumeRaftFatalHandle::is_fatal),
            )
            .finish()
    }
}

impl<L: ReplicatedLog + ?Sized> RaftVolumeLog<L> {
    /// Wrap a [`ReplicatedLog`] replica as a [`VolumeLog`].
    pub fn new(log: Arc<L>) -> Self {
        Self {
            log,
            peer_addrs: Arc::new(RwLock::new(HashMap::new())),
            snapshot_provider: None,
            compacted_provider: None,
            fatal_handle: None,
        }
    }

    fn check_not_fatal(&self) -> Result<(), VolumeError> {
        if let Some(msg) = self.fatal_error() {
            return Err(VolumeError::CorruptLog(msg));
        }
        Ok(())
    }

    /// Attach a `NodeId -> client address` lookup table used to populate
    /// [`VolumeError::NotLeader::leader_hint`].
    pub fn with_peer_addrs(self, peer_addrs: HashMap<NodeId, String>) -> Self {
        *self.peer_addrs.write().unwrap_or_else(|e| e.into_inner()) = peer_addrs;
        self
    }

    /// Register or update a single peer's client service address hint.
    pub fn set_peer_addr(&self, node_id: NodeId, addr: String) {
        self.peer_addrs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(node_id, addr);
    }

    /// Borrow the underlying [`ReplicatedLog`] handle.
    pub fn inner(&self) -> &Arc<L> {
        &self.log
    }

    /// Execute a linearizable Raft `ReadIndex` barrier on this replica.
    pub fn read_index(&self) -> Result<u64, VolumeError> {
        self.check_not_fatal()?;
        let idx = self.log.read_index().map_err(|e| self.map_raft_error(e))?;
        self.check_not_fatal()?;
        Ok(idx)
    }

    pub fn is_leader(&self) -> bool {
        self.log.is_leader()
    }

    pub fn leader_id(&self) -> Option<NodeId> {
        self.log.leader_id()
    }

    pub fn node_id(&self) -> NodeId {
        self.log.node_id()
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.log.local_addr()
    }

    pub fn add_learner(&self, node_id: NodeId, addr: SocketAddr) -> Result<u64, VolumeError> {
        self.check_not_fatal()?;
        let idx = self
            .log
            .add_learner(node_id, addr)
            .map_err(|e| self.map_raft_error(e))?;
        self.check_not_fatal()?;
        Ok(idx)
    }

    pub fn promote_learner(&self, node_id: NodeId) -> Result<u64, VolumeError> {
        self.check_not_fatal()?;
        let idx = self
            .log
            .promote_learner(node_id)
            .map_err(|e| self.map_raft_error(e))?;
        self.check_not_fatal()?;
        Ok(idx)
    }

    pub fn remove_voter(&self, node_id: NodeId) -> Result<u64, VolumeError> {
        self.check_not_fatal()?;
        let idx = self
            .log
            .remove_voter(node_id)
            .map_err(|e| self.map_raft_error(e))?;
        self.check_not_fatal()?;
        Ok(idx)
    }

    pub fn shutdown(&self) {
        self.log.shutdown();
        if let Some(ref handle) = self.fatal_handle {
            handle.join_shutdown();
        }
    }

    pub fn kill(&self) {
        self.log.kill();
        if let Some(ref handle) = self.fatal_handle {
            handle.join_shutdown();
        }
    }

    fn resolve_leader_hint(&self, leader_hint: Option<NodeId>) -> Option<String> {
        let id = leader_hint?;
        if let Some(addr) = self
            .peer_addrs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
        {
            return Some(addr.clone());
        }
        Some(format!("node-{id}"))
    }

    fn map_raft_error(&self, err: RaftError) -> VolumeError {
        if let Some(msg) = self.fatal_error() {
            return VolumeError::CorruptLog(msg);
        }
        map_raft_error_with_resolver(
            err,
            |hint| self.resolve_leader_hint(hint),
            || self.resolve_leader_hint(self.log.leader_id()),
        )
    }
}

fn map_raft_error_with_resolver(
    err: RaftError,
    resolve_hint: impl FnOnce(Option<NodeId>) -> Option<String>,
    resolve_current_leader: impl FnOnce() -> Option<String>,
) -> VolumeError {
    match err {
        RaftError::NotLeader {
            leader_hint,
            current_term,
        } => VolumeError::NotLeader {
            leader_hint: resolve_hint(leader_hint),
            term: current_term,
        },
        RaftError::StaleLeaderTerm { actual, .. } => VolumeError::NotLeader {
            leader_hint: resolve_current_leader(),
            term: actual,
        },
        RaftError::Timeout | RaftError::OutcomeUnknown { .. } => {
            VolumeError::Io(io::Error::new(ErrorKind::TimedOut, err.to_string()))
        }
        RaftError::Corruption(msg) => VolumeError::CorruptLog(msg),
        RaftError::InvalidConfig(msg) => VolumeError::InvalidArgument(msg),
        RaftError::Io(msg) => VolumeError::Io(io::Error::other(msg)),
        other => VolumeError::Io(io::Error::other(other.to_string())),
    }
}

#[cfg(test)]
fn map_raft_error(err: RaftError) -> VolumeError {
    map_raft_error_with_resolver(err, |hint| hint.map(|id| format!("node-{id}")), || None)
}

impl<S: StateMachine> RaftVolumeLog<RaftNode<S>> {
    /// Return the underlying `RaftNode`'s latest published applied index.
    pub fn applied_index(&self) -> u64 {
        self.log.applied_index()
    }

    /// Return the underlying `RaftNode`'s latest published snapshot index.
    pub fn snapshot_index(&self) -> u64 {
        self.log.snapshot_index()
    }

    /// Perform a Raft §3.10 planned leadership transfer to `target` (or the most caught-up voter
    /// when `None`), bounded by `timeout`.
    pub fn transfer_leadership(
        &self,
        target: Option<NodeId>,
        timeout: Duration,
    ) -> Result<NodeId, VolumeError> {
        self.check_not_fatal()?;
        let new_leader = self
            .log
            .transfer_leadership(target, timeout)
            .map_err(|e| self.map_raft_error(e))?;
        self.check_not_fatal()?;
        Ok(new_leader)
    }

    /// Attempt a bounded planned leadership transfer if this replica is currently leader and
    /// `transfer_budget > Duration::ZERO`, then unconditionally stop the Raft node.
    pub fn graceful_shutdown(&self, transfer_budget: Duration) -> Option<NodeId> {
        let transferred =
            if self.fatal_error().is_none() && !transfer_budget.is_zero() && self.is_leader() {
                self.transfer_leadership(None, transfer_budget).ok()
            } else {
                None
            };
        self.shutdown();
        transferred
    }
}

impl RaftVolumeLog<RaftNode<VolumeRaftStateMachine>> {
    /// Wrap a stateful [`RaftNode<VolumeRaftStateMachine>`] as a snapshot-capable
    /// [`RaftVolumeLog`], sharing a pre-captured [`VolumeRaftFatalHandle`] directly so the
    /// latched fatal decode message is never lost even if the node halts before wrapping.
    ///
    /// Installs the node-halt hook on `fatal_handle` so any fatal decode error immediately
    /// isolates and shuts down `node` from a dedicated thread.
    pub fn from_node_with_handle(
        node: Arc<RaftNode<VolumeRaftStateMachine>>,
        fatal_handle: VolumeRaftFatalHandle,
    ) -> Self {
        fatal_handle.bind_node(&node);
        Self::from_node_parts(node, Some(fatal_handle))
    }

    /// Wrap a stateful [`RaftNode<VolumeRaftStateMachine>`] as a snapshot-capable
    /// [`RaftVolumeLog`].
    ///
    /// Prefer [`Self::from_node_with_handle`] whenever the caller constructed the
    /// [`VolumeRaftStateMachine`] so the fatal-error handle is shared directly without querying
    /// the Raft actor.
    pub fn from_node(node: Arc<RaftNode<VolumeRaftStateMachine>>) -> Self {
        let fatal_handle = node.query_state(|sm| sm.fatal_handle()).ok();
        if let Some(ref handle) = fatal_handle {
            handle.bind_node(&node);
        }
        Self::from_node_parts(node, fatal_handle)
    }

    fn from_node_parts(
        node: Arc<RaftNode<VolumeRaftStateMachine>>,
        fatal_handle: Option<VolumeRaftFatalHandle>,
    ) -> Self {
        let snap_node = Arc::clone(&node);
        let snap_fatal = fatal_handle.clone();
        let provider: SnapshotProvider = Arc::new(move || {
            if let Some(msg) = snap_fatal
                .as_ref()
                .and_then(VolumeRaftFatalHandle::fatal_error)
            {
                return Err(VolumeError::CorruptLog(msg));
            }
            let map_query_err = |e: RaftError| {
                if let Some(msg) = snap_fatal
                    .as_ref()
                    .and_then(VolumeRaftFatalHandle::fatal_error)
                {
                    return VolumeError::CorruptLog(msg);
                }
                match e {
                    RaftError::Timeout => {
                        VolumeError::Io(io::Error::new(ErrorKind::TimedOut, e.to_string()))
                    }
                    RaftError::Corruption(msg) => VolumeError::CorruptLog(msg),
                    other => VolumeError::Io(io::Error::other(other.to_string())),
                }
            };
            // Fence with the Raft actor loop so `publish_status()` has flushed the latest
            // `applied_index` (including trailing `Noop` / `ConfigChange` entries that do not
            // invoke `StateMachine::apply`) before we read `published_applied`. Because
            // `published_applied` is loaded *before* the capture `query_state` runs on the
            // single-threaded actor, `sm` is guaranteed to have already applied every normal
            // entry `<= published_applied`, so advancing the snapshot watermark to
            // `sm.last_applied_index().max(published_applied)` can never skip a normal entry while
            // ensuring the snapshot always covers `RaftNode::snapshot_index()` even when
            // compaction landed on a leader no-op or membership change index.
            snap_node.query_state(|_| ()).map_err(map_query_err)?;
            let published_applied = snap_node.applied_index();
            let published_snapshot = snap_node.snapshot_index();
            let frozen = snap_node
                .query_state(move |sm| -> Result<Option<_>, VolumeError> {
                    if let Some(msg) = sm.fatal_error() {
                        return Err(VolumeError::CorruptLog(msg.to_owned()));
                    }
                    let sm_idx = sm.last_applied_index();
                    if sm_idx == 0 && published_snapshot == 0 {
                        Ok(None)
                    } else {
                        let effective = sm_idx.max(published_applied);
                        let mut frozen = sm.capture_frozen_snapshot();
                        frozen.advance_applied_index(effective);
                        Ok(Some(frozen))
                    }
                })
                .map_err(map_query_err)??;
            if let Some(msg) = snap_fatal
                .as_ref()
                .and_then(VolumeRaftFatalHandle::fatal_error)
            {
                return Err(VolumeError::CorruptLog(msg));
            }
            let Some(frozen) = frozen else {
                return Ok(None);
            };
            let idx = frozen.applied_index();
            let bytes = frozen.encode()?;
            if let Some(msg) = snap_fatal
                .as_ref()
                .and_then(VolumeRaftFatalHandle::fatal_error)
            {
                return Err(VolumeError::CorruptLog(msg));
            }
            Ok(Some((idx, bytes)))
        });
        let compacted_node = Arc::clone(&node);
        let compacted_fatal = fatal_handle.clone();
        let compacted_provider: CompactedIndexProvider = Arc::new(move || {
            if compacted_fatal
                .as_ref()
                .is_some_and(VolumeRaftFatalHandle::is_fatal)
            {
                return u64::MAX;
            }
            // Fence with the Raft actor loop before reading the `snapshot_index` atomic:
            // `NodeCmd::ReplayFrom` clamps against `core.snapshot_index()` and replies in Step 4
            // before `publish_status()` stores the new atomic watermark at the end of the loop
            // iteration. A subsequent `query_state` runs in the next iteration (strictly after
            // `publish_status()`). Fail closed (`u64::MAX`) if the actor timed out or stopped.
            if compacted_node.query_state(|_| ()).is_err() {
                return u64::MAX;
            }
            if compacted_fatal
                .as_ref()
                .is_some_and(VolumeRaftFatalHandle::is_fatal)
            {
                return u64::MAX;
            }
            compacted_node.snapshot_index()
        });
        Self {
            log: node,
            peer_addrs: Arc::new(RwLock::new(HashMap::new())),
            snapshot_provider: Some(provider),
            compacted_provider: Some(compacted_provider),
            fatal_handle,
        }
    }
}

impl<L: ReplicatedLog + ?Sized> VolumeLog for RaftVolumeLog<L> {
    fn append(&self, payload: &[u8]) -> Result<u64, VolumeError> {
        self.check_not_fatal()?;
        let receipt = self
            .log
            .propose(payload.to_vec())
            .map_err(|e| self.map_raft_error(e))?;
        self.check_not_fatal()?;
        Ok(receipt.index)
    }

    fn replay_from(&self, from_index: u64) -> Result<Vec<LogEntry>, VolumeError> {
        self.check_not_fatal()?;
        let entries = self
            .log
            .replay_from(from_index)
            .map_err(|e| self.map_raft_error(e))?;
        self.check_not_fatal()?;
        Ok(entries
            .into_iter()
            .map(|e| LogEntry {
                index: e.index,
                term: e.term,
                payload: e.payload,
            })
            .collect())
    }

    fn leader_term(&self) -> LeaderTerm {
        self.log.leader_term()
    }

    fn compact_up_to(&self, up_to_index: u64) -> Result<(), VolumeError> {
        self.check_not_fatal()?;
        self.log
            .compact_up_to(up_to_index)
            .map_err(|e| self.map_raft_error(e))?;
        self.check_not_fatal()?;
        Ok(())
    }

    fn last_index(&self) -> u64 {
        self.log.last_index()
    }

    fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, VolumeError> {
        self.check_not_fatal()?;
        match &self.snapshot_provider {
            Some(provider) => provider(),
            None => Ok(None),
        }
    }

    fn compacted_up_to(&self) -> u64 {
        self.compacted_provider.as_ref().map_or(0, |f| f())
    }

    fn ensure_leader_committed_index(&self) -> Result<u64, VolumeError> {
        self.check_not_fatal()?;
        let idx = if self.log.has_lease() {
            self.log.last_index()
        } else {
            self.log.read_index().map_err(|e| self.map_raft_error(e))?
        };
        self.check_not_fatal()?;
        Ok(idx)
    }

    fn leader_status_hint(&self) -> Option<(bool, LeaderTerm, u64)> {
        Some((
            self.log.is_leader(),
            self.log.leader_term(),
            self.log.last_index(),
        ))
    }

    fn fatal_error(&self) -> Option<String> {
        self.fatal_handle
            .as_ref()
            .and_then(VolumeRaftFatalHandle::fatal_error)
    }
}

/// Pure-Rust CRC32C (Castagnoli) table generated at compile time.
const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0x82F6_3B78;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

pub(crate) fn crc32c_update(mut crc: u32, bytes: &[u8]) -> u32 {
    crc = !crc;
    for &b in bytes {
        let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32C_TABLE[idx];
    }
    !crc
}

fn record_crc(kind: u8, index: u64, term: u64, payload: &[u8]) -> u32 {
    let mut header = [0u8; 21];
    header[0] = kind;
    header[1..9].copy_from_slice(&index.to_le_bytes());
    header[9..17].copy_from_slice(&term.to_le_bytes());
    header[17..21].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    let crc = crc32c_update(0, &header);
    crc32c_update(crc, payload)
}

fn encode_wal_file_header() -> [u8; WAL_FILE_HEADER_LEN] {
    let mut out = [0u8; WAL_FILE_HEADER_LEN];
    out[0..4].copy_from_slice(&WAL_MAGIC);
    out[4..6].copy_from_slice(&WAL_VERSION.to_le_bytes());
    // bytes 6..12 reserved zero
    out
}

fn encode_record(kind: u8, index: u64, term: u64, payload: &[u8]) -> Result<Vec<u8>, VolumeError> {
    if payload.len() > MAX_WAL_RECORD_PAYLOAD {
        return Err(VolumeError::InvalidArgument(format!(
            "WAL record payload {} exceeds max {MAX_WAL_RECORD_PAYLOAD}",
            payload.len()
        )));
    }
    let crc = record_crc(kind, index, term, payload);
    let mut out = Vec::with_capacity(WAL_RECORD_HEADER_LEN + payload.len());
    out.push(kind);
    out.extend_from_slice(&index.to_le_bytes());
    out.extend_from_slice(&term.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

struct WalInner {
    term: LeaderTerm,
    last_index: u64,
    compacted_up_to: u64,
    entries: BTreeMap<u64, LogEntry>,
    backing: Option<DiskBacking>,
}

struct DiskBacking {
    state_dir: PathBuf,
    wal_path: PathBuf,
    file: File,
}

/// Durable append-only length-prefixed, CRC32C-validated WAL implementing [`VolumeLog`],
/// with an in-memory mode for fast unit tests.
pub struct LocalWalVolumeLog {
    inner: Mutex<WalInner>,
}

impl std::fmt::Debug for LocalWalVolumeLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("LocalWalVolumeLog")
            .field("term", &guard.term)
            .field("last_index", &guard.last_index)
            .field("compacted_up_to", &guard.compacted_up_to)
            .field("retained_entries", &guard.entries.len())
            .field("durable", &guard.backing.is_some())
            .finish()
    }
}

impl LocalWalVolumeLog {
    /// Create a purely in-memory [`LocalWalVolumeLog`] starting at `LeaderTerm(1)`.
    pub fn in_memory() -> Self {
        Self {
            inner: Mutex::new(WalInner {
                term: LeaderTerm(1),
                last_index: 0,
                compacted_up_to: 0,
                entries: BTreeMap::new(),
                backing: None,
            }),
        }
    }

    /// Open or initialize a durable WAL inside `state_dir` (`<state_dir>/volume.wal`).
    ///
    /// Existing records are validated end-to-end with CRC32C checksums before returning.
    pub fn open(state_dir: impl AsRef<Path>) -> Result<Self, VolumeError> {
        let state_dir = state_dir.as_ref().to_path_buf();
        fs::create_dir_all(&state_dir)?;
        let wal_path = state_dir.join("volume.wal");

        let mut term = LeaderTerm(1);
        let mut last_index = 0u64;
        let mut compacted_up_to = 0u64;
        let mut entries = BTreeMap::new();

        if wal_path.exists() {
            let mut raw = Vec::new();
            File::open(&wal_path)?.read_to_end(&mut raw)?;
            parse_wal_bytes(
                &raw,
                &mut term,
                &mut last_index,
                &mut compacted_up_to,
                &mut entries,
            )?;
        } else {
            let mut f = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&wal_path)?;
            f.write_all(&encode_wal_file_header())?;
            f.sync_all()?;
        }

        let file = OpenOptions::new().append(true).open(&wal_path)?;

        Ok(Self {
            inner: Mutex::new(WalInner {
                term,
                last_index,
                compacted_up_to,
                entries,
                backing: Some(DiskBacking {
                    state_dir,
                    wal_path,
                    file,
                }),
            }),
        })
    }

    /// Return the compacted log watermark (`0` if never compacted).
    pub fn compacted_up_to(&self) -> u64 {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.compacted_up_to
    }
}

fn parse_wal_bytes(
    raw: &[u8],
    term: &mut LeaderTerm,
    last_index: &mut u64,
    compacted_up_to: &mut u64,
    entries: &mut BTreeMap<u64, LogEntry>,
) -> Result<(), VolumeError> {
    if raw.len() < WAL_FILE_HEADER_LEN {
        return Err(VolumeError::CorruptLog(format!(
            "WAL file truncated before header: {} < {WAL_FILE_HEADER_LEN}",
            raw.len()
        )));
    }
    if raw[0..4] != WAL_MAGIC {
        return Err(VolumeError::CorruptLog(format!(
            "invalid WAL magic: {:?}",
            &raw[0..4]
        )));
    }
    let version = u16::from_le_bytes([raw[4], raw[5]]);
    if version != WAL_VERSION {
        return Err(VolumeError::CorruptLog(format!(
            "unsupported WAL version: {version}"
        )));
    }
    if raw[6..12] != [0u8; 6] {
        return Err(VolumeError::CorruptLog(
            "non-zero reserved bytes in WAL file header".into(),
        ));
    }

    let mut cursor = WAL_FILE_HEADER_LEN;
    let mut expected_next_index = 1u64;
    let mut marker_last_index = 0u64;
    while cursor < raw.len() {
        if raw.len() - cursor < WAL_RECORD_HEADER_LEN {
            return Err(VolumeError::CorruptLog(format!(
                "truncated WAL record header at byte {cursor}"
            )));
        }
        let kind = raw[cursor];
        let index = u64::from_le_bytes(raw[cursor + 1..cursor + 9].try_into().expect("8 bytes"));
        let rec_term =
            u64::from_le_bytes(raw[cursor + 9..cursor + 17].try_into().expect("8 bytes"));
        let payload_len =
            u32::from_le_bytes(raw[cursor + 17..cursor + 21].try_into().expect("4 bytes")) as usize;
        let expected_crc =
            u32::from_le_bytes(raw[cursor + 21..cursor + 25].try_into().expect("4 bytes"));

        if payload_len > MAX_WAL_RECORD_PAYLOAD {
            return Err(VolumeError::CorruptLog(format!(
                "WAL record payload_len {payload_len} exceeds limit at byte {cursor}"
            )));
        }

        let payload_start = cursor + WAL_RECORD_HEADER_LEN;
        let payload_end = payload_start.checked_add(payload_len).ok_or_else(|| {
            VolumeError::CorruptLog(format!("WAL record length overflow at byte {cursor}"))
        })?;
        if payload_end > raw.len() {
            return Err(VolumeError::CorruptLog(format!(
                "truncated WAL record payload at byte {cursor}: need {payload_len} bytes, have {}",
                raw.len() - payload_start
            )));
        }

        let payload = &raw[payload_start..payload_end];
        let actual_crc = record_crc(kind, index, rec_term, payload);
        if actual_crc != expected_crc {
            return Err(VolumeError::CorruptLog(format!(
                "WAL CRC32C mismatch at byte {cursor} (index {index}): expected {expected_crc:#010x}, got {actual_crc:#010x}"
            )));
        }

        if rec_term > term.0 {
            *term = LeaderTerm(rec_term);
        }

        match kind {
            REC_KIND_ENTRY => {
                if index != expected_next_index {
                    return Err(VolumeError::CorruptLog(format!(
                        "non-monotonic WAL entry index: expected {expected_next_index}, got {index}"
                    )));
                }
                expected_next_index = index.saturating_add(1);
                *last_index = (*last_index).max(index);
                entries.insert(
                    index,
                    LogEntry {
                        index,
                        term: LeaderTerm(rec_term),
                        payload: payload.to_vec(),
                    },
                );
            }
            REC_KIND_TERM_ADVANCE => {
                if rec_term < term.0 {
                    return Err(VolumeError::CorruptLog(format!(
                        "term regressed in WAL: {rec_term} < {}",
                        term.0
                    )));
                }
                *term = LeaderTerm(rec_term);
            }
            REC_KIND_COMPACT_MARKER => {
                if payload.len() != 8 {
                    return Err(VolumeError::CorruptLog(format!(
                        "invalid compact marker payload length: {}",
                        payload.len()
                    )));
                }
                let marker_last = u64::from_le_bytes(payload.try_into().expect("8 bytes"));
                *compacted_up_to = (*compacted_up_to).max(index);
                marker_last_index = marker_last_index.max(marker_last).max(index);
                expected_next_index = expected_next_index.max((*compacted_up_to).saturating_add(1));
                entries.retain(|&k, _| k > *compacted_up_to);
            }
            other => {
                return Err(VolumeError::CorruptLog(format!(
                    "unknown WAL record kind {other} at byte {cursor}"
                )));
            }
        }

        cursor = payload_end;
    }

    *last_index = (*last_index).max(marker_last_index).max(*compacted_up_to);

    Ok(())
}

fn rewrite_wal_atomic(
    backing: &mut DiskBacking,
    term: LeaderTerm,
    last_index: u64,
    compacted_up_to: u64,
    entries: &BTreeMap<u64, LogEntry>,
) -> Result<(), VolumeError> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let (mut tmp_file, tmp_path) = loop {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = backing
            .state_dir
            .join(format!(".volume.wal.tmp-{pid}-{seq}"));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => break (f, path),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(VolumeError::Io(err)),
        }
    };

    let write_res: Result<(), VolumeError> = (|| {
        tmp_file.write_all(&encode_wal_file_header())?;
        let marker_rec = encode_record(
            REC_KIND_COMPACT_MARKER,
            compacted_up_to,
            term.0,
            &last_index.to_le_bytes(),
        )?;
        tmp_file.write_all(&marker_rec)?;
        for entry in entries.values() {
            let rec = encode_record(REC_KIND_ENTRY, entry.index, entry.term.0, &entry.payload)?;
            tmp_file.write_all(&rec)?;
        }
        tmp_file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        drop(tmp_file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    drop(tmp_file);
    fs::rename(&tmp_path, &backing.wal_path)?;
    sync_dir(&backing.state_dir)?;
    backing.file = OpenOptions::new().append(true).open(&backing.wal_path)?;
    Ok(())
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    let f = File::open(dir)?;
    let _ = f.sync_all();
    Ok(())
}

impl VolumeLog for LocalWalVolumeLog {
    fn append(&self, payload: &[u8]) -> Result<u64, VolumeError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let next_index = guard
            .last_index
            .checked_add(1)
            .ok_or_else(|| VolumeError::InvalidArgument("WAL log index overflowed u64".into()))?;
        let term = guard.term;
        let encoded = encode_record(REC_KIND_ENTRY, next_index, term.0, payload)?;

        if let Some(backing) = guard.backing.as_mut() {
            backing.file.write_all(&encoded)?;
            backing.file.sync_data()?;
        }

        guard.last_index = next_index;
        guard.entries.insert(
            next_index,
            LogEntry {
                index: next_index,
                term,
                payload: payload.to_vec(),
            },
        );
        Ok(next_index)
    }

    fn replay_from(&self, from_index: u64) -> Result<Vec<LogEntry>, VolumeError> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let out = guard
            .entries
            .range(from_index..)
            .map(|(_, entry)| entry.clone())
            .collect();
        Ok(out)
    }

    fn leader_term(&self) -> LeaderTerm {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.term
    }

    fn advance_term_for_test(&self) -> LeaderTerm {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let new_term = LeaderTerm(guard.term.0.saturating_add(1));
        if let Ok(encoded) = encode_record(REC_KIND_TERM_ADVANCE, 0, new_term.0, &[])
            && let Some(backing) = guard.backing.as_mut()
        {
            let _ = backing.file.write_all(&encoded);
            let _ = backing.file.sync_data();
        }
        guard.term = new_term;
        new_term
    }

    fn compact_up_to(&self, up_to_index: u64) -> Result<(), VolumeError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let target = up_to_index.min(guard.last_index);
        if target <= guard.compacted_up_to {
            return Ok(());
        }

        let term = guard.term;
        let last_index = guard.last_index;
        let entries_next: BTreeMap<u64, LogEntry> = guard
            .entries
            .iter()
            .filter(|&(&k, _)| k > target)
            .map(|(&k, v)| (k, v.clone()))
            .collect();

        // Persist the compacted WAL atomically BEFORE mutating in-memory state so an I/O
        // failure never drops entries from memory while disk still retains the old WAL.
        if let Some(backing) = guard.backing.as_mut() {
            rewrite_wal_atomic(backing, term, last_index, target, &entries_next)?;
        }

        guard.compacted_up_to = target;
        guard.entries = entries_next;
        Ok(())
    }

    fn last_index(&self) -> u64 {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.last_index
    }

    fn compacted_up_to(&self) -> u64 {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.compacted_up_to
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("rvisor-vol-log-{label}-{}-{n}", std::process::id()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn wal_append_replay_compact_and_reopen() {
        let dir = TempDir::new("reopen");
        {
            let log = LocalWalVolumeLog::open(&dir.0).expect("open wal");
            assert_eq!(log.leader_term(), LeaderTerm(1));
            assert_eq!(log.last_index(), 0);
            assert_eq!(log.append(b"cmd-1").unwrap(), 1);
            assert_eq!(log.append(b"cmd-2").unwrap(), 2);
            assert_eq!(log.advance_term_for_test(), LeaderTerm(2));
            assert_eq!(log.append(b"cmd-3").unwrap(), 3);

            let entries = log.replay_from(2).unwrap();
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].index, 2);
            assert_eq!(entries[0].term, LeaderTerm(1));
            assert_eq!(entries[1].index, 3);
            assert_eq!(entries[1].term, LeaderTerm(2));
        }

        // Reopen and verify all entries and term survived.
        {
            let log = LocalWalVolumeLog::open(&dir.0).expect("reopen wal");
            assert_eq!(log.leader_term(), LeaderTerm(2));
            assert_eq!(log.last_index(), 3);
            let all = log.replay_from(1).unwrap();
            assert_eq!(all.len(), 3);
            assert_eq!(all[0].payload, b"cmd-1");
            assert_eq!(all[2].payload, b"cmd-3");

            // Compact up to 2, then append 4.
            log.compact_up_to(2).unwrap();
            assert_eq!(log.replay_from(1).unwrap().len(), 1);
            assert_eq!(log.append(b"cmd-4").unwrap(), 4);
        }

        // Reopen after compaction and verify continuity.
        {
            let log = LocalWalVolumeLog::open(&dir.0).expect("reopen compacted wal");
            assert_eq!(log.leader_term(), LeaderTerm(2));
            assert_eq!(log.last_index(), 4);
            assert_eq!(log.compacted_up_to(), 2);
            let remaining = log.replay_from(1).unwrap();
            assert_eq!(remaining.len(), 2);
            assert_eq!(remaining[0].index, 3);
            assert_eq!(remaining[1].index, 4);
            assert_eq!(log.append(b"cmd-5").unwrap(), 5);
        }
    }

    #[test]
    fn wal_detects_crc_corruption() {
        let dir = TempDir::new("corrupt");
        {
            let log = LocalWalVolumeLog::open(&dir.0).unwrap();
            log.append(b"hello-world").unwrap();
        }
        let wal_path = dir.0.join("volume.wal");
        let mut bytes = fs::read(&wal_path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x55;
        fs::write(&wal_path, &bytes).unwrap();

        let err = LocalWalVolumeLog::open(&dir.0).unwrap_err();
        assert!(matches!(err, VolumeError::CorruptLog(_)));
    }

    #[test]
    fn map_raft_error_covers_all_variants() {
        assert!(matches!(
            map_raft_error(RaftError::NotLeader {
                leader_hint: Some(2),
                current_term: LeaderTerm(4),
            }),
            VolumeError::NotLeader {
                leader_hint: Some(ref h),
                term: LeaderTerm(4),
            } if h == "node-2"
        ));
        assert!(matches!(
            map_raft_error(RaftError::StaleLeaderTerm {
                expected: LeaderTerm(2),
                actual: LeaderTerm(5),
            }),
            VolumeError::NotLeader {
                leader_hint: None,
                term: LeaderTerm(5),
            }
        ));
        assert!(matches!(
            map_raft_error(RaftError::Timeout),
            VolumeError::Io(ref e) if e.kind() == ErrorKind::TimedOut
        ));
        assert!(matches!(
            map_raft_error(RaftError::OutcomeUnknown {
                leader_hint: Some(3),
                current_term: LeaderTerm(6),
            }),
            VolumeError::Io(ref e) if e.kind() == ErrorKind::TimedOut
        ));
        assert!(matches!(
            map_raft_error(RaftError::Corruption("bad crc".into())),
            VolumeError::CorruptLog(ref m) if m == "bad crc"
        ));
        assert!(matches!(
            map_raft_error(RaftError::InvalidConfig("bad cfg".into())),
            VolumeError::InvalidArgument(ref m) if m == "bad cfg"
        ));
        assert!(matches!(
            map_raft_error(RaftError::Io("disk full".into())),
            VolumeError::Io(_)
        ));
        assert!(matches!(
            map_raft_error(RaftError::NodeStopped),
            VolumeError::Io(_)
        ));
    }
}
