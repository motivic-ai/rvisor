//! Stateful Raft [`StateMachine`] for `rvisor-infra-volume` (`VolumeRaftStateMachine`).
//!
//! Applies committed `LogCommand` WAL entries in exact Raft log order and produces canonical
//! CRC32C-verified `RVVR` snapshots (`VOLUME_RAFT_SNAPSHOT_MAGIC`) so `compact_up_to`,
//! off-loop async compaction (`begin_async_snapshot`), and `InstallSnapshot` transfer complete
//! compacted volume metadata (volumes, inodes, extents, CoW tree roots, snapshots, leases,
//! recalls, byte-range locks, sessions, and quotas) to lagging followers and newly joined
//! learners without blocking Raft heartbeats.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use rvisor_infra_log::raft::{
    EntryKind, RaftNode, RaftWal, ReplicatedLog, StateMachine, WalDurability,
};
use rvisor_protocol::LeaderTerm;

use crate::error::VolumeError;
use crate::service::{
    ApplyError, FrozenVolumeSnapshot, VolumeServiceConfig, VolumeStateMachineCore,
    validate_log_command_payload, validate_snapshot_bytes,
};

/// Pre-validate an existing Raft state directory before spawning `RaftNode<VolumeRaftStateMachine>`.
///
/// Refuses any recovered `RVVR` snapshot whose version/contents are invalid and any recovered
/// `EntryKind::Normal` WAL record that cannot be decoded as a current-version `LogCommand`
/// (e.g., unsupported `LOG_CMD_VERSION == 1`), so an upgraded node fails cleanly at startup
/// before serving.
pub fn validate_raft_state_dir(
    raft_dir: &Path,
    durability: WalDurability,
) -> Result<(), VolumeError> {
    if durability == WalDurability::InMemory {
        return Ok(());
    }
    if !raft_dir.join("raft.wal").is_file() && !raft_dir.join("raft.snap").is_file() {
        return Ok(());
    }
    let (wal, recovered) = RaftWal::open_and_recover(raft_dir, durability)
        .map_err(|e| VolumeError::CorruptLog(format!("failed to recover Raft state dir: {e}")))?;
    drop(wal);
    if let Some(ref snap) = recovered.snapshot {
        validate_snapshot_bytes(&snap.data)?;
    }
    for entry in &recovered.entries {
        if entry.kind == EntryKind::Normal {
            validate_log_command_payload(entry.index, &entry.payload)?;
        }
    }
    Ok(())
}

fn encode_apply_error(msg: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + msg.len());
    out.push(1);
    out.extend_from_slice(msg.as_bytes());
    out
}

type ShutdownHookFn = Box<dyn Fn() + Send + Sync>;

struct HookSlot {
    hook: Option<ShutdownHookFn>,
    triggered: bool,
    fired: bool,
}

struct FatalShutdownState {
    fatal_error: OnceLock<String>,
    hook: Mutex<HookSlot>,
    shutdown_join: Arc<Mutex<Option<thread::JoinHandle<()>>>>,
}

/// Shared handle to a [`VolumeRaftStateMachine`]'s latched fatal decode error and Raft node-halt
/// hook.
///
/// Capture via [`VolumeRaftStateMachine::fatal_handle`] *before* calling [`RaftNode::spawn`] and
/// pass to [`crate::RaftVolumeLog::from_node_with_handle`] so the latched error message can never
/// be lost when the node stops itself immediately upon latching a fatal decode error.
#[derive(Clone)]
pub struct VolumeRaftFatalHandle {
    inner: Arc<FatalShutdownState>,
}

impl std::fmt::Debug for VolumeRaftFatalHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VolumeRaftFatalHandle")
            .field("fatal_error", &self.inner.fatal_error.get())
            .finish()
    }
}

impl VolumeRaftFatalHandle {
    fn new() -> Self {
        Self {
            inner: Arc::new(FatalShutdownState {
                fatal_error: OnceLock::new(),
                hook: Mutex::new(HookSlot {
                    hook: None,
                    triggered: false,
                    fired: false,
                }),
                shutdown_join: Arc::new(Mutex::new(None)),
            }),
        }
    }

    /// Return the latched fatal decode error message, if any.
    pub fn fatal_error(&self) -> Option<String> {
        self.inner.fatal_error.get().cloned()
    }

    /// Return `true` if a fatal decode error has been latched.
    pub fn is_fatal(&self) -> bool {
        self.inner.fatal_error.get().is_some()
    }

    /// Install a shutdown hook holding a [`std::sync::Weak`] reference to `node` so that the
    /// moment [`VolumeRaftStateMachine::apply`] latches a fatal decode error (or immediately if
    /// one was already latched), `node`'s peer transport is isolated and `node.shutdown()` is
    /// invoked from a dedicated thread (avoiding self-join deadlock on the Raft actor thread).
    pub fn bind_node(&self, node: &Arc<RaftNode<VolumeRaftStateMachine>>) {
        let weak = Arc::downgrade(node);
        let join_slot = Arc::clone(&self.inner.shutdown_join);
        let hook: ShutdownHookFn = Box::new(move || {
            let Some(node) = weak.upgrade() else {
                return;
            };
            // Isolate peer sockets synchronously (deadlock-free leaf lock on TcpTransport's
            // active_streams) so no further AppendEntriesResp, votes, or heartbeats leave the
            // node even before the halt thread is scheduled.
            node.set_partitioned(true);
            // Spawn a dedicated thread to call `node.shutdown()`, since `StateMachine::apply`
            // runs on the Raft actor thread and `RaftNode::shutdown()` joins that thread.
            // The slot is locked before the thread exists, so `join_shutdown` cannot find it
            // empty while the halt thread is already running.
            let node_id = node.node_id();
            let mut guard = join_slot.lock().unwrap_or_else(|e| e.into_inner());
            let spawned = thread::Builder::new()
                .name(format!("rvisor-vol-raft-halt-{node_id}"))
                .spawn(move || {
                    node.shutdown();
                });
            if let Ok(handle) = spawned {
                *guard = Some(handle);
            }
        });

        let to_fire = {
            let mut slot = self.inner.hook.lock().unwrap_or_else(|e| e.into_inner());
            if slot.fired {
                None
            } else if slot.triggered {
                slot.fired = true;
                Some(hook)
            } else {
                slot.hook = Some(hook);
                None
            }
        };
        if let Some(f) = to_fire {
            f();
        }
    }

    fn trigger_shutdown(&self) {
        let to_fire = {
            let mut slot = self.inner.hook.lock().unwrap_or_else(|e| e.into_inner());
            slot.triggered = true;
            if !slot.fired
                && let Some(f) = slot.hook.take()
            {
                slot.fired = true;
                Some(f)
            } else {
                None
            }
        };
        if let Some(f) = to_fire {
            f();
        }
    }

    /// Wait for any spawned poison-shutdown thread to finish joining the Raft actor and flushing
    /// the WAL writer.
    pub(crate) fn join_shutdown(&self) {
        if let Some(handle) = self
            .inner
            .shutdown_join
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

/// Deterministic Raft [`StateMachine`] for `rvisor-infra-volume`.
pub struct VolumeRaftStateMachine {
    core: VolumeStateMachineCore,
    applied_bytes: Arc<AtomicU64>,
    fatal: VolumeRaftFatalHandle,
    stop_signal: Option<Arc<AtomicBool>>,
}

impl Default for VolumeRaftStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for VolumeRaftStateMachine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VolumeRaftStateMachine")
            .field("last_applied_index", &self.core.last_applied_index())
            .field("last_applied_term", &self.core.last_applied_term())
            .field("volumes", &self.core.volume_count())
            .field("fatal_error", &self.fatal.inner.fatal_error.get())
            .finish()
    }
}

impl VolumeRaftStateMachine {
    /// Create a fresh deterministic [`VolumeRaftStateMachine`].
    pub fn new() -> Self {
        Self {
            core: VolumeStateMachineCore::new(),
            applied_bytes: Arc::new(AtomicU64::new(0)),
            fatal: VolumeRaftFatalHandle::new(),
            stop_signal: None,
        }
    }

    /// Create a fresh deterministic [`VolumeRaftStateMachine`].
    ///
    /// Committed-record application is independent of applying-node [`VolumeServiceConfig`];
    /// `_config` is accepted for caller compatibility and ignored.
    pub fn with_config(_config: VolumeServiceConfig) -> Self {
        Self::new()
    }

    /// Attach a process-wide stop flag that is set immediately if a fatal undecodable committed
    /// log record is encountered during `StateMachine::apply`.
    pub fn with_stop_signal(mut self, stop: Arc<AtomicBool>) -> Self {
        self.stop_signal = Some(stop);
        self
    }

    /// Return the fatal decode error message if this state machine has halted due to an
    /// undecodable committed log record.
    pub fn fatal_error(&self) -> Option<&str> {
        self.fatal.inner.fatal_error.get().map(String::as_str)
    }

    /// Return a cloneable handle sharing this state machine's latched fatal error and node-halt
    /// hook. Capture before [`RaftNode::spawn`] and pass to
    /// [`crate::RaftVolumeLog::from_node_with_handle`].
    pub fn fatal_handle(&self) -> VolumeRaftFatalHandle {
        self.fatal.clone()
    }

    /// Highest Raft log index applied to this state machine (`0` if empty).
    pub fn last_applied_index(&self) -> u64 {
        self.core.last_applied_index()
    }

    /// Highest Raft leader term observed by this state machine.
    pub fn last_applied_term(&self) -> LeaderTerm {
        self.core.last_applied_term()
    }

    /// Number of volumes currently tracked in this state machine.
    pub fn volume_count(&self) -> usize {
        self.core.volume_count()
    }

    /// Return the active session's `client_instance` for `(volume_id, job_id)`, if any.
    pub fn session_client_instance(
        &self,
        volume_id: crate::VolumeId,
        job_id: rvisor_protocol::JobId,
    ) -> Option<u64> {
        self.core.session_client_instance(volume_id, job_id)
    }

    /// Return the number of cached `applied_seqs` entries on the active session for `(volume_id, job_id)`.
    pub fn session_applied_seq_count(
        &self,
        volume_id: crate::VolumeId,
        job_id: rvisor_protocol::JobId,
    ) -> Option<usize> {
        self.core.session_applied_seq_count(volume_id, job_id)
    }

    /// Return the recorded pause `(until_unix_ms, announced_epoch)` for `job_id`, if any.
    pub fn pause_entry(
        &self,
        job_id: rvisor_protocol::JobId,
    ) -> Option<(u64, rvisor_protocol::PlacementEpoch)> {
        self.core.pause_entry(job_id)
    }

    /// Return the number of pause entries currently held in this Raft state machine.
    pub fn pause_count(&self) -> usize {
        self.core.pause_count()
    }

    /// Return the pending recall's `silence_deadline_ms` for `(volume_id, inode, job_id)`, if any.
    pub fn file_recall_silence_deadline(
        &self,
        volume_id: crate::VolumeId,
        inode: crate::InodeId,
        job_id: rvisor_protocol::JobId,
    ) -> Option<u64> {
        self.core
            .file_recall_silence_deadline(volume_id, inode, job_id)
    }

    /// Monotonic counter of Raft log payload bytes applied to this state machine.
    pub fn applied_bytes_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.applied_bytes)
    }

    /// Total Raft log payload bytes applied to this state machine.
    pub fn applied_bytes(&self) -> u64 {
        self.applied_bytes.load(Ordering::Relaxed)
    }

    /// Capture a point-in-time [`FrozenVolumeSnapshot`] so binary serialization and CRC32C
    /// computation execute off the Raft actor thread.
    pub(crate) fn capture_frozen_snapshot(&self) -> FrozenVolumeSnapshot {
        self.core.capture_frozen_snapshot()
    }

    /// Restore directly from a canonical `RVVR` snapshot byte slice (useful for unit tests).
    pub fn restore_from_bytes(&mut self, bytes: &[u8]) -> Result<(), VolumeError> {
        self.core.restore_snapshot(bytes)
    }

    /// Encode the current state machine into canonical CRC32C-verified `RVVR` bytes.
    pub fn encode_to_bytes(&self) -> Result<Vec<u8>, VolumeError> {
        self.core.encode_snapshot()
    }
}

impl StateMachine for VolumeRaftStateMachine {
    fn apply(&mut self, index: u64, term: LeaderTerm, payload: &[u8]) -> Vec<u8> {
        if let Some(msg) = self.fatal.inner.fatal_error.get() {
            return encode_apply_error(msg);
        }
        if index <= self.core.last_applied_index() {
            return Vec::new();
        }
        self.applied_bytes
            .fetch_add(payload.len() as u64, Ordering::Relaxed);
        match self.core.apply_committed(index, term, payload) {
            Ok(()) => Vec::new(),
            Err(ApplyError::Command(err)) => encode_apply_error(&err.to_string()),
            Err(ApplyError::FatalDecode { message }) => {
                let _ = self.fatal.inner.fatal_error.set(message.clone());
                if let Some(ref stop) = self.stop_signal {
                    stop.store(true, Ordering::SeqCst);
                }
                self.fatal.trigger_shutdown();
                encode_apply_error(&message)
            }
        }
    }

    fn on_leader_noop(&mut self, term: LeaderTerm) {
        if self.fatal.inner.fatal_error.get().is_none() {
            self.core.on_leader_noop(term);
        }
    }

    fn encode_snapshot(&self) -> Result<Vec<u8>, String> {
        if let Some(msg) = self.fatal.inner.fatal_error.get() {
            return Err(msg.clone());
        }
        self.core.encode_snapshot().map_err(|e| e.to_string())
    }

    fn begin_async_snapshot(&self) -> Option<Box<dyn FnOnce() -> Vec<u8> + Send + 'static>> {
        if self.fatal.inner.fatal_error.get().is_some() {
            return None;
        }
        let frozen = self.capture_frozen_snapshot();
        // Pre-validate all wire length/string caps before returning `Some(...)`: a panic inside
        // the background async-snapshot thread would leave `RaftNode`'s `in_flight_compaction`
        // wedged. If any cap is exceeded, return `None` so `RaftNode` falls back to synchronous
        // `encode_snapshot() -> Result<Vec<u8>, String>` and surfaces the error cleanly.
        if frozen.validate_wire_limits().is_err() {
            return None;
        }
        // `frozen` holds an owned clone of in-memory volume metadata (all large file bytes live
        // in the shared `BlobStore`), so binary encoding and CRC32C run completely off the Raft
        // actor thread without stalling heartbeats or WAL appends.
        Some(Box::new(move || {
            frozen
                .encode()
                .expect("pre-validated VolumeRaftStateMachine snapshot encode cannot fail")
        }))
    }

    fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), String> {
        if let Some(msg) = self.fatal.inner.fatal_error.get() {
            return Err(msg.clone());
        }
        self.core.restore_snapshot(bytes).map_err(|e| e.to_string())
    }
}
