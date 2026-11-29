#![forbid(unsafe_code)]

//! TiKV `raft-rs` (`RawNode<MemStorage>`) actor loop with concurrent message-send,
//! WAL group commit, `LeaderTerm` tracking, dynamic `ConfChangeV2` membership,
//! and periodic log compaction.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use protobuf::Message as ProtoMessage;
use raft::eraftpb::{
    ConfChange, ConfChangeSingle, ConfChangeType, ConfChangeV2, ConfState, EntryType,
    Message as RaftMsg,
};
use raft::prelude::*;
use raft::storage::MemStorage;
use raft::{Config, RawNode, StateRole};
use rvisor_protocol::{LeaderTerm, ShardId};
use spike_common::{
    BatchApplyOutcome, DurabilityMode, HardStateRecord, ShardStateMachine, WalFile, now_unix_ms,
};

use crate::transport::TcpTransport;

/// 10 ms tick * heartbeat_tick(3) = 30 ms heartbeat; election_tick(12) = 120..240 ms election.
pub const TICK_INTERVAL: Duration = Duration::from_millis(10);

pub(crate) enum ActorEvent {
    Raft(RaftMsg),
    Cmd(ClientCmd),
}

#[derive(Clone, Debug)]
pub enum ProposalError {
    NotLeader {
        leader_hint: Option<u64>,
        current_term: LeaderTerm,
    },
    RaftErr(String),
    NodeStopped,
}

#[derive(Clone, Debug)]
pub enum MembershipAction {
    AddLearner { id: u64, addr: SocketAddr },
    PromoteLearner { id: u64 },
    RemoveVoter { id: u64 },
}

pub(crate) enum ClientCmd {
    Propose {
        payload: Vec<u8>,
        collect_items: bool,
        reply: mpsc::SyncSender<Result<BatchApplyOutcome, ProposalError>>,
    },
    ChangeMembership {
        action: MembershipAction,
        reply: mpsc::SyncSender<Result<u64, ProposalError>>,
    },
    RegisterPeer {
        id: u64,
        addr: SocketAddr,
    },
    IsLearnerCaughtUp {
        learner_id: u64,
        target_index: u64,
        reply: mpsc::SyncSender<bool>,
    },
    SnapshotState {
        reply: mpsc::SyncSender<ShardStateMachine>,
    },
    Shutdown,
}

pub struct BoundNode {
    pub addr: SocketAddr,
    pub(crate) transport: TcpTransport,
    pub(crate) event_tx: mpsc::Sender<ActorEvent>,
    pub(crate) event_rx: mpsc::Receiver<ActorEvent>,
}

impl BoundNode {
    pub fn bind() -> std::io::Result<Self> {
        let (event_tx, event_rx) = mpsc::channel::<ActorEvent>();
        let rpc_tx = event_tx.clone();
        let transport = TcpTransport::bind(move |msg| rpc_tx.send(ActorEvent::Raft(msg)).is_ok())?;
        let addr = transport.local_addr();
        Ok(Self {
            addr,
            transport,
            event_tx,
            event_rx,
        })
    }
}

pub struct TikvRaftHandle {
    pub id: u64,
    pub addr: SocketAddr,
    event_tx: mpsc::Sender<ActorEvent>,
    is_leader: Arc<AtomicBool>,
    leader_id: Arc<AtomicU64>,
    current_term: Arc<AtomicU64>,
    commit_index: Arc<AtomicU64>,
    killed: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl TikvRaftHandle {
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        id: u64,
        shard_id: ShardId,
        durability: DurabilityMode,
        wal_path: Option<PathBuf>,
        initial_voters: Vec<u64>,
        initial_learners: Vec<u64>,
        peer_addrs: Vec<(u64, SocketAddr)>,
        bound: Option<BoundNode>,
    ) -> std::io::Result<Self> {
        let BoundNode {
            addr,
            mut transport,
            event_tx,
            event_rx,
        } = match bound {
            Some(b) => b,
            None => BoundNode::bind()?,
        };
        for &(pid, paddr) in &peer_addrs {
            if pid != id {
                transport.register_peer(pid, paddr);
            }
        }

        let wal = WalFile::open(durability, wal_path.as_deref())?;
        let storage = if initial_voters.is_empty() && initial_learners.is_empty() {
            MemStorage::new()
        } else {
            MemStorage::new_with_conf_state(ConfState::from((initial_voters, initial_learners)))
        };

        let logger = slog::Logger::root(slog::Discard, slog::o!());
        let cfg = Config {
            id,
            election_tick: 12,
            heartbeat_tick: 3,
            max_size_per_msg: 16 * 1024 * 1024,
            max_inflight_msgs: 256,
            applied: 0,
            pre_vote: false,
            check_quorum: true,
            ..Default::default()
        };
        let raw_node = RawNode::new(&cfg, storage, &logger)
            .map_err(|e| std::io::Error::other(format!("RawNode::new: {e}")))?;

        let is_leader = Arc::new(AtomicBool::new(false));
        let leader_id = Arc::new(AtomicU64::new(0));
        let current_term = Arc::new(AtomicU64::new(0));
        let commit_index = Arc::new(AtomicU64::new(0));
        let killed = Arc::new(AtomicBool::new(false));

        let actor = TikvRaftActor {
            id,
            raw_node,
            sm: ShardStateMachine::new(shard_id),
            wal,
            transport,
            event_rx,
            next_prop_id: 1,
            propose_waiters: HashMap::new(),
            conf_waiters: HashMap::new(),
            last_applied: 0,
            is_leader: Arc::clone(&is_leader),
            leader_id: Arc::clone(&leader_id),
            current_term: Arc::clone(&current_term),
            commit_index: Arc::clone(&commit_index),
            killed: Arc::clone(&killed),
        };

        let handle = thread::spawn(move || actor.run());
        Ok(Self {
            id,
            addr,
            event_tx,
            is_leader,
            leader_id,
            current_term,
            commit_index,
            killed,
            thread: Mutex::new(Some(handle)),
        })
    }

    pub fn is_leader(&self) -> bool {
        !self.killed.load(Ordering::Acquire) && self.is_leader.load(Ordering::Acquire)
    }

    pub fn leader_hint(&self) -> Option<u64> {
        let v = self.leader_id.load(Ordering::Acquire);
        if v == 0 { None } else { Some(v) }
    }

    pub fn current_term(&self) -> LeaderTerm {
        LeaderTerm(self.current_term.load(Ordering::Acquire))
    }

    pub fn commit_index(&self) -> u64 {
        self.commit_index.load(Ordering::Acquire)
    }

    pub fn register_peer(&self, id: u64, addr: SocketAddr) {
        let _ = self
            .event_tx
            .send(ActorEvent::Cmd(ClientCmd::RegisterPeer { id, addr }));
    }

    pub fn propose(
        &self,
        payload: Vec<u8>,
        collect_items: bool,
        timeout: Duration,
    ) -> Result<BatchApplyOutcome, ProposalError> {
        if self.killed.load(Ordering::Acquire) {
            return Err(ProposalError::NodeStopped);
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.event_tx
            .send(ActorEvent::Cmd(ClientCmd::Propose {
                payload,
                collect_items,
                reply: tx,
            }))
            .map_err(|_| ProposalError::NodeStopped)?;
        rx.recv_timeout(timeout)
            .unwrap_or(Err(ProposalError::NodeStopped))
    }

    pub fn change_membership(
        &self,
        action: MembershipAction,
        timeout: Duration,
    ) -> Result<u64, ProposalError> {
        if self.killed.load(Ordering::Acquire) {
            return Err(ProposalError::NodeStopped);
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.event_tx
            .send(ActorEvent::Cmd(ClientCmd::ChangeMembership {
                action,
                reply: tx,
            }))
            .map_err(|_| ProposalError::NodeStopped)?;
        rx.recv_timeout(timeout)
            .unwrap_or(Err(ProposalError::NodeStopped))
    }

    pub fn is_learner_caught_up(&self, learner_id: u64, target_index: u64) -> bool {
        if self.killed.load(Ordering::Acquire) {
            return false;
        }
        let (tx, rx) = mpsc::sync_channel(1);
        if self
            .event_tx
            .send(ActorEvent::Cmd(ClientCmd::IsLearnerCaughtUp {
                learner_id,
                target_index,
                reply: tx,
            }))
            .is_err()
        {
            return false;
        }
        rx.recv_timeout(Duration::from_millis(500)).unwrap_or(false)
    }

    pub fn state_machine_snapshot(&self) -> Option<ShardStateMachine> {
        if self.killed.load(Ordering::Acquire) {
            return None;
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.event_tx
            .send(ActorEvent::Cmd(ClientCmd::SnapshotState { reply: tx }))
            .ok()?;
        rx.recv_timeout(Duration::from_secs(2)).ok()
    }

    pub fn kill(&self) {
        if self.killed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.is_leader.store(false, Ordering::Release);
        let _ = self.event_tx.send(ActorEvent::Cmd(ClientCmd::Shutdown));
        if let Some(h) = self.thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}

impl Drop for TikvRaftHandle {
    fn drop(&mut self) {
        self.kill();
    }
}

struct PendingPropose {
    collect_items: bool,
    reply: mpsc::SyncSender<Result<BatchApplyOutcome, ProposalError>>,
}

struct TikvRaftActor {
    id: u64,
    raw_node: RawNode<MemStorage>,
    sm: ShardStateMachine,
    wal: WalFile,
    transport: TcpTransport,
    event_rx: mpsc::Receiver<ActorEvent>,
    next_prop_id: u64,
    propose_waiters: HashMap<u64, PendingPropose>,
    conf_waiters: HashMap<u64, mpsc::SyncSender<Result<u64, ProposalError>>>,
    last_applied: u64,

    is_leader: Arc<AtomicBool>,
    leader_id: Arc<AtomicU64>,
    current_term: Arc<AtomicU64>,
    commit_index: Arc<AtomicU64>,
    killed: Arc<AtomicBool>,
}

impl TikvRaftActor {
    fn publish_status(&self) {
        let role = self.raw_node.raft.state;
        self.is_leader
            .store(role == StateRole::Leader, Ordering::Release);
        self.leader_id
            .store(self.raw_node.raft.leader_id, Ordering::Release);
        self.current_term
            .store(self.raw_node.raft.term, Ordering::Release);
        self.commit_index
            .store(self.raw_node.raft.raft_log.committed, Ordering::Release);
    }

    fn run(mut self) {
        let mut next_tick = Instant::now() + TICK_INTERVAL;
        let mut shutdown = false;
        let mut drained = Vec::with_capacity(64);

        while !shutdown && !self.killed.load(Ordering::Acquire) {
            let now = Instant::now();
            let wait = next_tick.saturating_duration_since(now);

            let first = match self.event_rx.recv_timeout(wait) {
                Ok(ev) => Some(ev),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };

            drained.clear();
            if let Some(ev) = first {
                drained.push(ev);
            }
            while let Ok(ev) = self.event_rx.try_recv() {
                drained.push(ev);
            }

            for ev in drained.drain(..) {
                match ev {
                    ActorEvent::Raft(msg) => {
                        let _ = self.raw_node.step(msg);
                    }
                    ActorEvent::Cmd(cmd) => match cmd {
                        ClientCmd::Shutdown => {
                            shutdown = true;
                            break;
                        }
                        ClientCmd::RegisterPeer { id, addr } => {
                            if id != self.id {
                                self.transport.register_peer(id, addr);
                            }
                        }
                        ClientCmd::Propose {
                            payload,
                            collect_items,
                            reply,
                        } => {
                            if self.raw_node.raft.state != StateRole::Leader {
                                let hint = self.raw_node.raft.leader_id;
                                let _ = reply.send(Err(ProposalError::NotLeader {
                                    leader_hint: if hint == 0 { None } else { Some(hint) },
                                    current_term: LeaderTerm(self.raw_node.raft.term),
                                }));
                                continue;
                            }
                            let prop_id = self.next_prop_id;
                            self.next_prop_id += 1;
                            let ctx = prop_id.to_le_bytes().to_vec();
                            match self.raw_node.propose(ctx, payload) {
                                Ok(()) => {
                                    self.propose_waiters.insert(
                                        prop_id,
                                        PendingPropose {
                                            collect_items,
                                            reply,
                                        },
                                    );
                                }
                                Err(e) => {
                                    let _ = reply.send(Err(ProposalError::RaftErr(e.to_string())));
                                }
                            }
                        }
                        ClientCmd::ChangeMembership { action, reply } => {
                            self.handle_membership(action, reply);
                        }
                        ClientCmd::IsLearnerCaughtUp {
                            learner_id,
                            target_index,
                            reply,
                        } => {
                            let caught = self
                                .raw_node
                                .raft
                                .prs()
                                .get(learner_id)
                                .is_some_and(|pr| pr.matched >= target_index);
                            let _ = reply.send(caught);
                        }
                        ClientCmd::SnapshotState { reply } => {
                            let _ = reply.send(self.sm.clone());
                        }
                    },
                }
            }

            if shutdown || self.killed.load(Ordering::Acquire) {
                break;
            }

            let now = Instant::now();
            while now >= next_tick {
                self.raw_node.tick();
                next_tick += TICK_INTERVAL;
            }

            self.process_ready();
        }

        // Fail any remaining waiters on shutdown/kill.
        for (_, w) in self.propose_waiters.drain() {
            let _ = w.reply.send(Err(ProposalError::NodeStopped));
        }
        for (_, w) in self.conf_waiters.drain() {
            let _ = w.send(Err(ProposalError::NodeStopped));
        }
        self.transport.shutdown();
    }

    fn handle_membership(
        &mut self,
        action: MembershipAction,
        reply: mpsc::SyncSender<Result<u64, ProposalError>>,
    ) {
        if self.raw_node.raft.state != StateRole::Leader {
            let hint = self.raw_node.raft.leader_id;
            let _ = reply.send(Err(ProposalError::NotLeader {
                leader_hint: if hint == 0 { None } else { Some(hint) },
                current_term: LeaderTerm(self.raw_node.raft.term),
            }));
            return;
        }
        let mut single = ConfChangeSingle::default();
        match action {
            MembershipAction::AddLearner { id, addr } => {
                self.transport.register_peer(id, addr);
                single.set_change_type(ConfChangeType::AddLearnerNode);
                single.set_node_id(id);
            }
            MembershipAction::PromoteLearner { id } => {
                single.set_change_type(ConfChangeType::AddNode);
                single.set_node_id(id);
            }
            MembershipAction::RemoveVoter { id } => {
                single.set_change_type(ConfChangeType::RemoveNode);
                single.set_node_id(id);
            }
        }
        let mut cc = ConfChangeV2::default();
        cc.mut_changes().push(single);

        let prop_id = self.next_prop_id;
        self.next_prop_id += 1;
        let ctx = prop_id.to_le_bytes().to_vec();
        match self.raw_node.propose_conf_change(ctx, cc) {
            Ok(()) => {
                self.conf_waiters.insert(prop_id, reply);
            }
            Err(e) => {
                let _ = reply.send(Err(ProposalError::RaftErr(e.to_string())));
            }
        }
    }

    fn process_ready(&mut self) {
        if !self.raw_node.has_ready() {
            return;
        }

        let mut ready = self.raw_node.ready();

        // 1. Pipelined replication: send non-persisted messages (leader AppendEntries)
        //    BEFORE local WAL write + fdatasync so leader and follower I/O overlap!
        for msg in ready.take_messages() {
            self.transport.send_msg(&msg);
        }

        // 2. Snapshot install if present.
        let store = self.raw_node.raft.raft_log.store.clone();
        if !ready.snapshot().is_empty() {
            let snap = ready.snapshot().clone();
            if !snap.data.is_empty()
                && let Ok(restored) = ShardStateMachine::decode_snapshot(&snap.data)
            {
                self.sm = restored;
                self.last_applied = snap.get_metadata().index;
            }
            let _ = store.wl().apply_snapshot(snap);
        }

        // 3. Persist hard-state + all ready entries in ONE WAL write + single fdatasync!
        let hs_rec = ready.hs().map(|hs| HardStateRecord {
            term: hs.term,
            voted_for: hs.vote,
            commit: hs.commit,
        });
        let entries = ready.entries();
        if hs_rec.is_some() || !entries.is_empty() {
            let wal_iter = entries.iter().map(|e| (e.term, e.index, e.data.as_ref()));
            let _ = self.wal.append_batch_with_hard_state(hs_rec, wal_iter);
        }
        if !entries.is_empty() {
            let _ = store.wl().append(entries);
        }
        if let Some(hs) = ready.hs() {
            store.wl().set_hardstate(hs.clone());
        }

        // 4. Send persisted messages (follower AppendEntriesResponse, RequestVoteResponse).
        for msg in ready.take_persisted_messages() {
            self.transport.send_msg(&msg);
        }

        // 5. Apply committed entries from Ready.
        let committed = ready.take_committed_entries();
        self.apply_entries(committed, &store);

        // 6. Advance Ready -> LightReady and process newly available messages & commits.
        let mut light_rd = self.raw_node.advance(ready);
        if let Some(commit) = light_rd.commit_index() {
            store.wl().mut_hard_state().set_commit(commit);
        }
        for msg in light_rd.take_messages() {
            self.transport.send_msg(&msg);
        }
        let light_committed = light_rd.take_committed_entries();
        self.apply_entries(light_committed, &store);
        self.raw_node.advance_apply();

        // 7. Periodic log compaction (matching Arm A & Arm B's 2048-entry horizon).
        {
            let first = store.first_index().unwrap_or(1);
            let last = store.last_index().unwrap_or(0);
            if last > first + 2048 && self.last_applied > first + 512 {
                let compact_to = self.last_applied - 512;
                let _ = store.wl().compact(compact_to);
            }
        }

        // If we lost leadership, fail orphaned waiters promptly so retrying clients switch.
        if self.raw_node.raft.state != StateRole::Leader && !self.propose_waiters.is_empty() {
            let hint = self.raw_node.raft.leader_id;
            let err = ProposalError::NotLeader {
                leader_hint: if hint == 0 { None } else { Some(hint) },
                current_term: LeaderTerm(self.raw_node.raft.term),
            };
            for (_, w) in self.propose_waiters.drain() {
                let _ = w.reply.send(Err(err.clone()));
            }
        }

        self.publish_status();
    }

    fn apply_entries(&mut self, entries: Vec<Entry>, store: &MemStorage) {
        if entries.is_empty() {
            return;
        }
        let now_ms = now_unix_ms();
        for entry in entries {
            let idx = entry.index;
            let term = entry.term;
            if idx <= self.last_applied {
                continue;
            }
            match entry.get_entry_type() {
                EntryType::EntryNormal => {
                    if !entry.data.is_empty() {
                        let prop_id = if entry.context.len() == 8 {
                            Some(u64::from_le_bytes(entry.context[0..8].try_into().unwrap()))
                        } else {
                            None
                        };
                        let waiter = prop_id.and_then(|id| self.propose_waiters.remove(&id));
                        let collect_items = waiter.as_ref().is_some_and(|w| w.collect_items);
                        let outcome = self
                            .sm
                            .apply_create_batch(
                                idx,
                                LeaderTerm(term),
                                &entry.data,
                                now_ms,
                                collect_items,
                            )
                            .expect("valid committed create batch");
                        if let Some(w) = waiter {
                            let _ = w.reply.send(Ok(outcome));
                        }
                    }
                }
                EntryType::EntryConfChange => {
                    if let Ok(cc) = ConfChange::parse_from_bytes(&entry.data)
                        && let Ok(cs) = self.raw_node.apply_conf_change(&cc)
                    {
                        store.wl().set_conf_state(cs);
                    }
                    if entry.context.len() == 8 {
                        let prop_id = u64::from_le_bytes(entry.context[0..8].try_into().unwrap());
                        if let Some(tx) = self.conf_waiters.remove(&prop_id) {
                            let _ = tx.send(Ok(idx));
                        }
                    }
                }
                EntryType::EntryConfChangeV2 => {
                    if let Ok(cc) = ConfChangeV2::parse_from_bytes(&entry.data)
                        && let Ok(cs) = self.raw_node.apply_conf_change(&cc)
                    {
                        store.wl().set_conf_state(cs);
                    }
                    if entry.context.len() == 8 {
                        let prop_id = u64::from_le_bytes(entry.context[0..8].try_into().unwrap());
                        if let Some(tx) = self.conf_waiters.remove(&prop_id) {
                            let _ = tx.send(Ok(idx));
                        }
                    }
                }
            }
            self.last_applied = idx;
        }
    }
}
