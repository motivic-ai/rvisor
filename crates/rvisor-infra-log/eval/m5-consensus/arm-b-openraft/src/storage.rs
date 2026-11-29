#![forbid(unsafe_code)]

//! OpenRaft v0.10 `RaftLogStorage` and `RaftStateMachine` backed by the exact same
//! `spike_common::WalFile` (with async group-commit WAL thread) and `ShardStateMachine`.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::io;
use std::ops::RangeBounds;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

use futures_util::{Stream, TryStreamExt};
use openraft::entry::RaftEntry;
use openraft::storage::{
    EntryResponder, IOFlushed, LogState, RaftLogReader, RaftLogStorage, RaftSnapshotBuilder,
    RaftStateMachine, Snapshot, SnapshotMeta,
};
use openraft::type_config::alias::{
    EntryOf, LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf, VoteOf,
};
use openraft::{EntryPayload, StoredMembership};
use rvisor_protocol::{LeaderTerm, ShardId};
use spike_common::{DurabilityMode, HardStateRecord, ShardStateMachine, WalFile, now_unix_ms};

use crate::{BatchResponse, TypeConfig};

struct WalOp {
    entries: Vec<(u64, u64, Vec<u8>)>,
    hard_state: Option<HardStateRecord>,
    callback: Option<IOFlushed<TypeConfig>>,
    done_tx: Option<mpsc::SyncSender<io::Result<()>>>,
}

struct WalWriterHandle {
    tx: mpsc::Sender<WalOp>,
    _thread: Option<JoinHandle<()>>,
}

impl WalWriterHandle {
    fn spawn(mut wal: WalFile) -> Self {
        let (tx, rx) = mpsc::channel::<WalOp>();
        let handle = thread::spawn(move || {
            let mut batch_ops: Vec<WalOp> = Vec::with_capacity(64);
            while let Ok(first) = rx.recv() {
                batch_ops.clear();
                batch_ops.push(first);
                while let Ok(more) = rx.try_recv() {
                    batch_ops.push(more);
                }

                // Coalesce all queued OpenRaft appends + hard-state updates into ONE
                // WAL write_all + single fdatasync (true group commit)!
                let last_hs = batch_ops.iter().rev().find_map(|op| op.hard_state);
                let flat_entries = batch_ops.iter().flat_map(|op| {
                    op.entries
                        .iter()
                        .map(|(term, idx, payload)| (*term, *idx, payload.as_slice()))
                });
                let res = wal.append_batch_with_hard_state(last_hs, flat_entries);

                for op in batch_ops.drain(..) {
                    let op_res = match &res {
                        Ok(()) => Ok(()),
                        Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
                    };
                    if let Some(cb) = op.callback {
                        cb.io_completed(op_res);
                    } else if let Some(done) = op.done_tx {
                        let _ = done.send(op_res);
                    }
                }
            }
        });
        Self {
            tx,
            _thread: Some(handle),
        }
    }
}

struct LogStoreInner {
    last_purged_log_id: Option<LogIdOf<TypeConfig>>,
    committed: Option<LogIdOf<TypeConfig>>,
    vote: Option<VoteOf<TypeConfig>>,
    log: BTreeMap<u64, EntryOf<TypeConfig>>,
}

/// Shared log storage implementing both `RaftLogStorage` and `RaftLogReader`.
#[derive(Clone)]
pub struct SpikeLogStore {
    durability: DurabilityMode,
    inner: Arc<Mutex<LogStoreInner>>,
    wal_writer: Option<Arc<WalWriterHandle>>,
}

impl SpikeLogStore {
    pub fn open(durability: DurabilityMode, wal_path: Option<PathBuf>) -> io::Result<Self> {
        let wal_writer = if durability == DurabilityMode::Mem {
            None
        } else {
            let wal = WalFile::open(durability, wal_path.as_deref())?;
            Some(Arc::new(WalWriterHandle::spawn(wal)))
        };
        Ok(Self {
            durability,
            inner: Arc::new(Mutex::new(LogStoreInner {
                last_purged_log_id: None,
                committed: None,
                vote: None,
                log: BTreeMap::new(),
            })),
            wal_writer,
        })
    }
}

impl RaftLogReader<TypeConfig> for SpikeLogStore {
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + Debug + Send>(
        &mut self,
        range: RB,
    ) -> Result<Vec<EntryOf<TypeConfig>>, io::Error> {
        let guard = self.inner.lock().unwrap();
        let entries = guard.log.range(range).map(|(_, e)| e.clone()).collect();
        Ok(entries)
    }

    async fn read_vote(&mut self) -> Result<Option<VoteOf<TypeConfig>>, io::Error> {
        let guard = self.inner.lock().unwrap();
        Ok(guard.vote)
    }
}

impl RaftLogStorage<TypeConfig> for SpikeLogStore {
    type LogReader = Self;

    async fn get_log_state(&mut self) -> Result<LogState<TypeConfig>, io::Error> {
        let guard = self.inner.lock().unwrap();
        let last_log_id = guard
            .log
            .iter()
            .next_back()
            .map(|(_, e)| e.log_id())
            .or(guard.last_purged_log_id);
        Ok(LogState {
            last_purged_log_id: guard.last_purged_log_id,
            last_log_id,
        })
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        self.clone()
    }

    async fn save_vote(&mut self, vote: &VoteOf<TypeConfig>) -> Result<(), io::Error> {
        let hs = {
            let mut guard = self.inner.lock().unwrap();
            guard.vote = Some(*vote);
            HardStateRecord {
                term: vote.leader_id().term,
                voted_for: vote.leader_id().voted_for,
                commit: guard.committed.map_or(0, |c| c.index),
            }
        };
        if let Some(writer) = &self.wal_writer {
            let (tx, rx) = mpsc::sync_channel(1);
            let _ = writer.tx.send(WalOp {
                entries: Vec::new(),
                hard_state: Some(hs),
                callback: None,
                done_tx: Some(tx),
            });
            rx.recv()
                .map_err(|_| io::Error::other("WAL writer exited"))??;
        }
        Ok(())
    }

    async fn save_committed(
        &mut self,
        committed: Option<LogIdOf<TypeConfig>>,
    ) -> Result<(), io::Error> {
        let mut guard = self.inner.lock().unwrap();
        guard.committed = committed;
        Ok(())
    }

    async fn read_committed(&mut self) -> Result<Option<LogIdOf<TypeConfig>>, io::Error> {
        let guard = self.inner.lock().unwrap();
        Ok(guard.committed)
    }

    async fn append<I>(
        &mut self,
        entries: I,
        callback: IOFlushed<TypeConfig>,
    ) -> Result<(), io::Error>
    where
        I: IntoIterator<Item = EntryOf<TypeConfig>> + Send,
        I::IntoIter: Send,
    {
        let mut wal_batch = if self.durability == DurabilityMode::Mem {
            Vec::new()
        } else {
            Vec::with_capacity(8)
        };

        {
            let mut guard = self.inner.lock().unwrap();
            for entry in entries {
                let log_id = entry.log_id();
                if self.durability != DurabilityMode::Mem {
                    let payload_bytes = match &entry.payload {
                        EntryPayload::Normal(req) => req.payload.clone(),
                        EntryPayload::Blank => Vec::new(),
                        EntryPayload::Membership(m) => bincode::serialize(m).unwrap_or_default(),
                    };
                    wal_batch.push((log_id.leader_id.term, log_id.index, payload_bytes));
                }
                guard.log.insert(log_id.index, entry);
            }
        }

        if let Some(writer) = &self.wal_writer {
            writer
                .tx
                .send(WalOp {
                    entries: wal_batch,
                    hard_state: None,
                    callback: Some(callback),
                    done_tx: None,
                })
                .map_err(|_| io::Error::other("WAL writer exited"))?;
        } else {
            callback.io_completed(Ok(()));
        }
        Ok(())
    }

    async fn truncate_after(
        &mut self,
        last_log_id: Option<LogIdOf<TypeConfig>>,
    ) -> Result<(), io::Error> {
        let mut guard = self.inner.lock().unwrap();
        let keep_until = last_log_id.map_or(0, |id| id.index);
        guard.log.split_off(&(keep_until + 1));
        Ok(())
    }

    async fn purge(&mut self, log_id: LogIdOf<TypeConfig>) -> Result<(), io::Error> {
        let mut guard = self.inner.lock().unwrap();
        guard.last_purged_log_id = Some(log_id);
        let tail = guard.log.split_off(&(log_id.index + 1));
        guard.log = tail;
        Ok(())
    }
}

struct StateMachineInner {
    last_applied_log: Option<LogIdOf<TypeConfig>>,
    last_membership: StoredMembershipOf<TypeConfig>,
    sm: ShardStateMachine,
    snapshot_idx: u64,
    current_snapshot: Option<(SnapshotMetaOf<TypeConfig>, Vec<u8>)>,
}

/// Shared OpenRaft state machine wrapping `spike_common::ShardStateMachine`.
#[derive(Clone)]
pub struct SpikeStateMachine {
    inner: Arc<Mutex<StateMachineInner>>,
}

impl SpikeStateMachine {
    pub fn new(shard_id: ShardId) -> Self {
        Self {
            inner: Arc::new(Mutex::new(StateMachineInner {
                last_applied_log: None,
                last_membership: StoredMembership::default(),
                sm: ShardStateMachine::new(shard_id),
                snapshot_idx: 0,
                current_snapshot: None,
            })),
        }
    }

    pub fn snapshot_sm(&self) -> ShardStateMachine {
        self.inner.lock().unwrap().sm.clone()
    }
}

impl RaftSnapshotBuilder<TypeConfig> for SpikeStateMachine {
    type SnapshotData = Vec<u8>;

    async fn build_snapshot(&mut self) -> Result<SnapshotOf<TypeConfig, Vec<u8>>, io::Error> {
        let mut guard = self.inner.lock().unwrap();
        guard.snapshot_idx += 1;
        let data = guard.sm.encode_snapshot();
        let meta = SnapshotMeta {
            last_log_id: guard.last_applied_log,
            last_membership: guard.last_membership.clone(),
        };
        guard.current_snapshot = Some((meta.clone(), data.clone()));
        Ok(Snapshot {
            meta,
            snapshot: data,
        })
    }
}

impl RaftStateMachine<TypeConfig> for SpikeStateMachine {
    type SnapshotData = Vec<u8>;
    type SnapshotBuilder = Self;

    async fn applied_state(
        &mut self,
    ) -> Result<(Option<LogIdOf<TypeConfig>>, StoredMembershipOf<TypeConfig>), io::Error> {
        let guard = self.inner.lock().unwrap();
        Ok((guard.last_applied_log, guard.last_membership.clone()))
    }

    async fn apply<Strm>(&mut self, mut entries: Strm) -> Result<(), io::Error>
    where
        Strm: Stream<Item = Result<EntryResponder<TypeConfig>, io::Error>> + Unpin + Send,
    {
        let now_ms = now_unix_ms();
        while let Some((entry, responder)) = entries.try_next().await? {
            let log_id = entry.log_id();
            let resp = {
                let mut guard = self.inner.lock().unwrap();
                guard.last_applied_log = Some(log_id);
                match entry.payload {
                    EntryPayload::Blank => BatchResponse {
                        log_index: log_id.index,
                        leader_term: log_id.leader_id.term,
                        ..Default::default()
                    },
                    EntryPayload::Membership(m) => {
                        guard.last_membership = StoredMembership::new(Some(log_id), m);
                        BatchResponse {
                            log_index: log_id.index,
                            leader_term: log_id.leader_id.term,
                            ..Default::default()
                        }
                    }
                    EntryPayload::Normal(req) => {
                        let outcome = guard
                            .sm
                            .apply_create_batch(
                                log_id.index,
                                LeaderTerm(log_id.leader_id.term),
                                &req.payload,
                                now_ms,
                                req.collect_items,
                            )
                            .map_err(|e| {
                                io::Error::new(io::ErrorKind::InvalidData, e.to_string())
                            })?;
                        BatchResponse::from_items(
                            outcome.log_index,
                            outcome.leader_term.0,
                            outcome.created_count,
                            outcome.deduped_count,
                            outcome.expired_count,
                            &outcome.items,
                        )
                    }
                }
            };
            if let Some(r) = responder {
                r.send(resp);
            }
        }
        Ok(())
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        self.clone()
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMetaOf<TypeConfig>,
        snapshot: Vec<u8>,
    ) -> Result<(), io::Error> {
        let restored = ShardStateMachine::decode_snapshot(&snapshot)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let mut guard = self.inner.lock().unwrap();
        guard.last_applied_log = meta.last_log_id;
        guard.last_membership = meta.last_membership.clone();
        guard.sm = restored;
        guard.current_snapshot = Some((meta.clone(), snapshot));
        Ok(())
    }

    async fn get_current_snapshot(
        &mut self,
    ) -> Result<Option<SnapshotOf<TypeConfig, Vec<u8>>>, io::Error> {
        let guard = self.inner.lock().unwrap();
        Ok(guard
            .current_snapshot
            .as_ref()
            .map(|(meta, data)| Snapshot {
                meta: meta.clone(),
                snapshot: data.clone(),
            }))
    }
}
