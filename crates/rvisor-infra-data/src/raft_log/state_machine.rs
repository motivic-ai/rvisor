use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use rvisor_blob::MemoryStore;
use rvisor_infra_log::raft::StateMachine;
use rvisor_protocol::LeaderTerm;

use crate::error::DataError;
use crate::log::LocalWalDataLog;
use crate::service::{
    DataService, DataServiceConfig, FrozenDataSnapshot, WalApplyError, wal_decode_message,
};
use crate::util::ManualClock;

pub(crate) struct Stopped {
    pub(crate) index: u64,
    pub(crate) error: DataError,
    pub(super) transfer_term: AtomicU64,
}

impl Stopped {
    pub(super) fn claim_transfer(&self, term: u64) -> bool {
        self.transfer_term.fetch_max(term, Ordering::Relaxed) < term
    }
}

fn error_response(err: &DataError) -> Vec<u8> {
    let mut response = vec![1];
    response.extend_from_slice(err.to_string().as_bytes());
    response
}

/// Deterministic Raft [`StateMachine`] for `rvisor-infra-data`.
///
/// Applies committed `WAL_CMD_*` records in exact Raft log order and produces canonical
/// CRC32C-verified `RVDS` snapshots so `compact_up_to` and `InstallSnapshot` transfer full
/// compacted primitive state to lagging followers and newly joined learners.
pub struct DataRaftStateMachine {
    state: DataService,
    last_applied_index: u64,
    last_applied_term: LeaderTerm,
    applied_bytes: Arc<AtomicU64>,
    pub(super) stopped: Arc<OnceLock<Stopped>>,
    #[cfg(test)]
    truncate_record: Option<Vec<u8>>,
}

impl Default for DataRaftStateMachine {
    fn default() -> Self {
        Self::new("local", 1)
    }
}

impl std::fmt::Debug for DataRaftStateMachine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DataRaftStateMachine")
            .field("region_name", &self.state.config().region_name)
            .field("region_id", &self.state.config().region_id)
            .field("last_applied_index", &self.last_applied_index)
            .field("last_applied_term", &self.last_applied_term)
            .finish()
    }
}

impl DataRaftStateMachine {
    /// Create a fresh deterministic [`DataRaftStateMachine`] for `(region_name, region_id)`.
    pub fn new(region_name: impl Into<String>, region_id: u32) -> Self {
        let cfg = DataServiceConfig {
            region_name: region_name.into(),
            region_id,
            ..DataServiceConfig::default()
        };
        let mut state = DataService::open(
            cfg,
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(ManualClock::new(0)),
        )
        .expect("in-memory state machine DataService init cannot fail");
        state
            .start_serving()
            .expect("in-memory state machine start_serving cannot fail");
        let stopped = Arc::default();
        state.actor_stop = Some(Arc::clone(&stopped));
        Self {
            state,
            last_applied_index: 0,
            last_applied_term: LeaderTerm(0),
            applied_bytes: Arc::new(AtomicU64::new(0)),
            stopped,
            #[cfg(test)]
            truncate_record: None,
        }
    }

    #[cfg(test)]
    pub(super) fn with_truncate_record(mut self, record: Vec<u8>) -> Self {
        self.truncate_record = Some(record);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_blob_store_for_test(
        blob_store: Arc<dyn rvisor_blob::BlobStore>,
        blob_spill_threshold: usize,
    ) -> Self {
        let cfg = DataServiceConfig {
            region_name: "local".into(),
            region_id: 1,
            blob_spill_threshold,
            ..DataServiceConfig::default()
        };
        let mut state = DataService::open(
            cfg,
            Arc::new(LocalWalDataLog::in_memory()),
            blob_store,
            Arc::new(ManualClock::new(0)),
        )
        .expect("in-memory state machine DataService init cannot fail");
        let stopped = Arc::default();
        state.actor_stop = Some(Arc::clone(&stopped));
        Self {
            state,
            last_applied_index: 0,
            last_applied_term: LeaderTerm(0),
            applied_bytes: Arc::new(AtomicU64::new(0)),
            stopped,
            truncate_record: None,
        }
    }

    /// Highest Raft log index applied to this state machine (`0` if empty).
    pub fn last_applied_index(&self) -> u64 {
        self.last_applied_index
    }

    /// Highest Raft leader term observed by this state machine.
    pub fn last_applied_term(&self) -> LeaderTerm {
        self.last_applied_term
    }

    /// Monotonic counter of Raft log payload bytes applied to this state machine.
    pub fn applied_bytes_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.applied_bytes)
    }

    /// Total Raft log payload bytes applied to this state machine.
    pub fn applied_bytes(&self) -> u64 {
        self.applied_bytes.load(Ordering::Relaxed)
    }

    /// Borrow the underlying deterministic [`DataService`] for read-only inspection via
    /// [`rvisor_infra_log::raft::RaftNode::query_state`].
    pub fn service(&self) -> &DataService {
        &self.state
    }

    /// Capture a point-in-time [`FrozenDataSnapshot`] with O(1) `Arc::clone` payload handles so
    /// encoding and CRC32C can run off the Raft actor thread.
    pub fn capture_frozen_snapshot(&self) -> Result<FrozenDataSnapshot, DataError> {
        self.state
            .capture_frozen_snapshot(self.last_applied_index, self.last_applied_term)
    }
}

impl StateMachine for DataRaftStateMachine {
    fn apply(&mut self, index: u64, term: LeaderTerm, payload: &[u8]) -> Vec<u8> {
        if let Some(stop) = self.stopped.get() {
            return error_response(&stop.error);
        }
        if index <= self.last_applied_index {
            return Vec::new();
        }
        #[cfg(test)]
        let payload = if self.truncate_record.as_deref() == Some(payload) {
            &payload[..payload.len().saturating_sub(1)]
        } else {
            payload
        };
        let new_term = (term > self.last_applied_term).then_some(term);
        let response = match self.state.apply_wal_command(
            payload,
            new_term,
            crate::service::SessionReplayMode::Strict,
        ) {
            Ok(()) => Vec::new(),
            Err(WalApplyError::Decode(err)) => {
                let stop = self.stopped.get_or_init(|| {
                    let reason = wal_decode_message(index, &err);
                    eprintln!("data state machine stopped: {reason}");
                    Stopped {
                        index,
                        error: DataError::Draining(reason),
                        transfer_term: AtomicU64::new(0),
                    }
                });
                return error_response(&stop.error);
            }
            Err(WalApplyError::Rejected(err) | WalApplyError::Storage(err)) => error_response(&err),
        };
        self.last_applied_index = index;
        self.last_applied_term = self.last_applied_term.max(term);
        self.applied_bytes
            .fetch_add(payload.len() as u64, Ordering::Relaxed);
        self.state.set_applied_index(index);
        response
    }

    fn stopped_at(&self) -> Option<u64> {
        self.stopped.get().map(|stop| stop.index)
    }

    fn on_leader_noop(&mut self, term: LeaderTerm) {
        if self.stopped.get().is_none() && term > self.last_applied_term {
            self.last_applied_term = term;
            self.state.on_leader_term_change(term);
        }
    }

    fn encode_snapshot(&self) -> Result<Vec<u8>, String> {
        self.capture_frozen_snapshot()
            .and_then(|frozen| frozen.encode())
            .map_err(|e| e.to_string())
    }

    fn begin_async_snapshot(&self) -> Option<Box<dyn FnOnce() -> Vec<u8> + Send + 'static>> {
        let frozen = self.capture_frozen_snapshot().ok()?;
        // `DataRaftStateMachine` owns a private in-memory `MemoryStore::new()` that never deletes
        // blobs, and `LockObject` lease snapshots are already captured inside `frozen`, so
        // `frozen.encode()` only reads immutable in-memory `Arc` slices / `MemoryStore` blobs and
        // computes CRC32C off the Raft actor thread.
        Some(Box::new(move || {
            frozen
                .encode()
                .expect("in-memory Raft state machine snapshot encode cannot fail")
        }))
    }

    fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), String> {
        let (applied_idx, applied_term) = self
            .state
            .restore_snapshot(bytes)
            .map_err(|e| e.to_string())?;
        self.last_applied_index = applied_idx;
        self.last_applied_term = applied_term;
        Ok(())
    }
}
