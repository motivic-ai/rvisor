use std::net::TcpListener;

use super::*;
use crate::raft::{LogEntry, read_raft_frame};

const TERM: LeaderTerm = LeaderTerm(1);
const LIMIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Machine {
    calls: Vec<u64>,
    stopped: Option<u64>,
    stop_at_noop: Option<u64>,
}

impl StateMachine for Machine {
    fn apply(&mut self, index: u64, _: LeaderTerm, payload: &[u8]) -> Vec<u8> {
        self.calls.push(index);
        if let Some(&n) = payload.first() {
            self.stopped = Some(u64::from(n));
        }
        Vec::new()
    }

    fn on_leader_noop(&mut self, _: LeaderTerm) {
        self.stopped = self.stopped.or(self.stop_at_noop);
    }

    fn stopped_at(&self) -> Option<u64> {
        self.stopped
    }

    fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.stopped = bytes.first().map(|&n| u64::from(n));
        Ok(())
    }

    fn encode_snapshot(&self) -> Result<Vec<u8>, String> {
        Ok(Vec::new())
    }
}

struct Group {
    node: RaftNode<Machine>,
    actor: RaftActor<Machine>,
    peer: TcpListener,
}

impl Group {
    fn new() -> Self {
        let bound = BoundRaftNode::bind_ephemeral().unwrap();
        let peer = TcpListener::bind("127.0.0.1:0").unwrap();
        let cluster =
            ClusterConfig::voters_only(vec![(1, peer.local_addr().unwrap()), (2, bound.addr)]);
        let mut cfg = RaftConfig::new(2, cluster, WalDurability::InMemory, None);
        cfg.pre_vote = false;
        cfg.lease_reads = true;
        let (node, actor) = RaftNode::build(cfg, Machine::default(), Some(bound)).unwrap();
        Self { node, actor, peer }
    }

    // RaftActor::run handles all inbound frames before draining their effects.
    fn pass(&mut self, frames: impl IntoIterator<Item = RaftRpc>) {
        let mut effects = Vec::new();
        for frame in frames {
            self.actor.core.handle_rpc(frame, 500, &mut effects);
        }
        self.actor.drain_effects(500, &mut effects);
        self.actor.publish_status();
    }

    fn elect(&mut self) {
        let mut effects = Vec::new();
        self.actor.core.tick(500, &mut effects);
        self.actor.drain_effects(500, &mut effects);
        self.pass([RaftRpc::RequestVoteResp {
            term: TERM,
            from: 1,
            vote_granted: true,
        }]);
        assert!(self.actor.core.is_leader());
        self.pass([ack(1, 0, false)]);
        assert_eq!(self.node.applied_index(), 1);
    }

    fn snapshot(&self, index: u64, data: Vec<u8>) -> RaftRpc {
        RaftRpc::InstallSnapshot {
            term: TERM,
            leader_id: 1,
            last_included_index: index,
            last_included_term: TERM,
            config: self.actor.core.config().clone(),
            offset: 0,
            done: true,
            data,
        }
    }
}

fn ack(index: u64, read_ctx: u64, stopped: bool) -> RaftRpc {
    RaftRpc::AppendEntriesResp {
        term: TERM,
        from: 1,
        success: true,
        match_index: index,
        conflict_term: LeaderTerm(0),
        conflict_index: 0,
        read_ctx,
        stopped,
    }
}

fn entry(index: u64, kind: EntryKind, payload: Vec<u8>) -> LogEntry {
    LogEntry {
        index,
        term: TERM,
        kind,
        payload,
    }
}

fn append(prev: u64, entries: Vec<LogEntry>, commit: u64) -> RaftRpc {
    RaftRpc::AppendEntries {
        term: TERM,
        leader_id: 1,
        prev_log_index: prev,
        prev_log_term: LeaderTerm(u64::from(prev != 0)),
        read_ctx: 0,
        leader_commit: commit,
        entries,
    }
}

#[test]
fn raft_stop_queued_timeout_now() {
    let mut group = Group::new();
    group.elect();
    let actor = &mut group.actor;
    let mut effects = Vec::new();
    actor.core.read_index(42, 500, &mut effects);
    let ctx = effects
        .iter()
        .find_map(|e| match e {
            RaftEffect::SendRpc {
                to: 1,
                rpc: RaftRpc::AppendEntries { read_ctx, .. },
            } => Some(*read_ctx),
            _ => None,
        })
        .unwrap();
    actor.drain_effects(500, &mut effects);
    group.pass([ack(1, ctx, false)]);
    let actor = &mut group.actor;
    assert!(actor.core.lease_until_ms().is_some());
    actor
        .core
        .propose_batch(vec![vec![]], None, 500, &mut effects)
        .unwrap();
    actor.drain_effects(500, &mut effects);
    let (reply, result) = mpsc::sync_channel(1);
    actor.handle_other_cmd(
        NodeCmd::TransferLeadership {
            target: Some(1),
            deadline: Instant::now() + LIMIT,
            reply,
        },
        500,
        &mut effects,
    );
    actor.drain_effects(500, &mut effects);
    actor.core.handle_rpc(ack(2, ctx, false), 500, &mut effects);
    assert!(effects.iter().any(|e| matches!(
        e,
        RaftEffect::SendRpc {
            to: 1,
            rpc: RaftRpc::TimeoutNow { .. }
        }
    )));
    actor.core.handle_rpc(ack(2, ctx, true), 500, &mut effects);
    actor.drain_effects(500, &mut effects);

    actor.core.read_index(43, 500, &mut effects);
    actor.drain_effects(500, &mut effects);
    let deadline = Instant::now() + LIMIT;
    group.peer.set_nonblocking(true).unwrap();
    let mut reader = loop {
        match group.peer.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::yield_now()
            }
            Err(e) => panic!("transfer peer accept: {e}"),
        }
    };
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("missing later read heartbeat");
        reader.set_read_timeout(Some(remaining)).unwrap();
        match read_raft_frame(&mut reader).unwrap() {
            RaftRpc::TimeoutNow { .. } => panic!("queued TimeoutNow reached the stopped peer"),
            RaftRpc::AppendEntries { read_ctx, .. } if read_ctx > ctx => break,
            _ => {}
        }
    }
    assert!(matches!(
        result.try_recv(),
        Ok(Err(RaftError::InvalidConfig(_)))
    ));
    assert_eq!(actor.core.lead_transferee(), None);
    assert_eq!(actor.core.lease_until_ms(), None);
}

#[test]
fn raft_stop_removed_peer_transport() {
    for (same_batch, readded) in [(false, false), (true, false), (false, true)] {
        let mut group = Group::new();
        let cfg = group.actor.core.config().clone();
        let removed = cfg
            .apply_change(&ConfChange::RemoveVoter { node_id: 1 })
            .unwrap();
        let bad = entry(1, EntryKind::Normal, vec![1]);
        let remove = entry(2, EntryKind::ConfChange, removed.encode());
        assert!(group.actor.transport.registered_peer_ids().contains(&1));
        if same_batch {
            group.pass([append(0, vec![bad, remove], 2)]);
        } else {
            group.pass([append(0, vec![bad], 1)]);
            let mut entries = vec![remove];
            if readded {
                let newer = removed
                    .apply_change(&ConfChange::AddLearner {
                        node_id: 1,
                        addr: group.peer.local_addr().unwrap(),
                    })
                    .unwrap();
                entries.push(entry(3, EntryKind::ConfChange, newer.encode()));
            }
            group.pass([append(1, entries, 1)]);
            assert!(
                group.actor.transport.registered_peer_ids().contains(&1),
                "uncommitted removal"
            );
            group.pass([append(2, vec![], 2)]);
        }
        assert_eq!(group.node.commit_index(), 2);
        assert_eq!(group.node.applied_index(), 0);
        assert_eq!(group.actor.sm.calls, [1]);
        assert_eq!(
            group.actor.transport.registered_peer_ids().contains(&1),
            readded,
            "same_batch={same_batch}, readded={readded}"
        );
    }
}

#[test]
fn raft_stop_keeps_a_voter_an_older_committed_configuration_lacks() {
    let mut group = Group::new();
    group.pass([append(0, vec![entry(1, EntryKind::Normal, vec![1])], 1)]);
    let peers = [3, 4].map(|_| TcpListener::bind("127.0.0.1:0").unwrap());
    let learner = |cfg: &ClusterConfig, node_id: NodeId| {
        let addr = peers[node_id as usize - 3].local_addr().unwrap();
        cfg.apply_change(&ConfChange::AddLearner { node_id, addr })
            .unwrap()
    };
    let with_3 = learner(group.actor.core.config(), 3);
    let with_4 = learner(&with_3, 4);
    let voter_4 = with_4
        .apply_change(&ConfChange::PromoteLearner { node_id: 4 })
        .unwrap();
    let without_4 = voter_4
        .apply_change(&ConfChange::RemoveVoter { node_id: 4 })
        .unwrap();
    // One pass of four frames: three configurations commit, and the removal of voter 4 is
    // appended only.
    let frames = [with_3, with_4, voter_4, without_4]
        .iter()
        .zip(2..)
        .map(|(cfg, index)| {
            let change = entry(index, EntryKind::ConfChange, cfg.encode());
            append(index - 1, vec![change], if index == 5 { 4 } else { 1 })
        })
        .collect::<Vec<_>>();
    group.pass(frames);
    assert_eq!(group.node.commit_index(), 4);
    assert_eq!(group.node.applied_index(), 0);
    let registered = group.actor.transport.registered_peer_ids();
    assert!(registered.contains(&4), "{registered:?}");
    group.pass([append(5, vec![], 5)]);
    let registered = group.actor.transport.registered_peer_ids();
    assert!(!registered.contains(&4), "{registered:?}");
    assert!(registered.contains(&3), "{registered:?}");
}

#[test]
fn raft_stop_undecodable_configuration_does_not_hide_a_removal() {
    let mut group = Group::new();
    let removed = group
        .actor
        .core
        .config()
        .apply_change(&ConfChange::RemoveVoter { node_id: 1 })
        .unwrap();
    group.pass([append(
        0,
        vec![
            entry(1, EntryKind::Normal, vec![1]),
            entry(2, EntryKind::ConfChange, removed.encode()),
            entry(3, EntryKind::ConfChange, vec![]),
        ],
        3,
    )]);
    assert_eq!(group.node.commit_index(), 3);
    assert_eq!(group.actor.fatal_error, None);
    let registered = group.actor.transport.registered_peer_ids();
    assert!(!registered.contains(&1), "{registered:?}");
}

#[test]
fn raft_stop_kept_by_a_snapshot_at_the_last_index() {
    let mut group = Group::new();
    group.pass([group.snapshot(u64::MAX, vec![1])]);
    assert_eq!(group.actor.fatal_error, None);
    assert_eq!(group.node.stopped_at(), Some(1));
    assert_eq!(group.node.applied_index(), 0);
}

#[test]
fn raft_stop_begins_only_in_apply() {
    let mut group = Group::new();
    group.actor.sm.stop_at_noop = Some(1);
    group.pass([append(
        0,
        vec![
            entry(1, EntryKind::Noop, vec![]),
            entry(2, EntryKind::Normal, vec![]),
        ],
        1,
    )]);
    // The no-op hook is given no index to report, so the node does not ask after it.
    assert_eq!(group.actor.sm.stopped_at(), Some(1));
    assert_eq!(group.node.stopped_at(), None);
    assert_eq!(group.node.applied_index(), 1);
    assert_eq!(group.actor.fatal_error, None);
    group.pass([append(2, vec![], 2)]);
    assert_eq!(group.actor.sm.calls, [2]);
    assert_eq!(
        group.actor.fatal_error,
        Some(RaftError::StateMachine(
            "stopped_at reported 1 after entry 2".into()
        ))
    );
    assert_eq!(group.node.applied_index(), 1);
}

#[test]
fn raft_stop_invalid_apply_report() {
    for report in [9, 0] {
        let mut group = Group::new();
        group.pass([append(
            0,
            vec![
                entry(1, EntryKind::Normal, vec![report]),
                entry(2, EntryKind::Normal, vec![]),
            ],
            2,
        )]);
        assert_eq!(group.actor.sm.calls, [1]);
        assert_eq!(
            group.actor.fatal_error,
            Some(RaftError::StateMachine(format!(
                "stopped_at reported {report} after entry 1"
            )))
        );
        group.actor.run();
        assert!(group.node.is_stopped());
        assert_eq!(group.node.applied_index(), 0);
    }
}

#[test]
fn raft_stop_zero_after_restore() {
    let mut group = Group::new();
    group.pass([group.snapshot(5, vec![0])]);
    assert!(
        matches!(group.actor.fatal_error, Some(RaftError::StateMachine(ref s)) if s.contains("zero"))
    );
    group.actor.run();
    assert!(group.node.is_stopped());
    assert_eq!(group.node.snapshot_index(), 0);
    assert_eq!(group.node.applied_index(), 0);
}

#[test]
fn raft_stop_commit_in_restore_pass() {
    let mut group = Group::new();
    group.pass([append(0, vec![entry(1, EntryKind::Normal, vec![1])], 1)]);
    group.pass([group.snapshot(3, vec![1])]);
    assert_eq!(group.node.stopped_at(), Some(1));
    assert_eq!(group.node.applied_index(), 0);
    let suffix = (4..=7)
        .map(|i| entry(i, EntryKind::Normal, vec![]))
        .collect();
    group.pass([append(3, suffix, 3)]);
    group.pass([group.snapshot(5, vec![]), append(7, vec![], 7)]);
    assert_eq!(group.actor.sm.calls, [1, 6, 7]);
    assert_eq!(group.node.stopped_at(), None);
    assert_eq!(group.node.applied_index(), 7);
}

#[test]
fn raft_stop_pending_read_and_configuration() {
    let mut group = Group::new();
    group.elect();
    let actor = &mut group.actor;
    let mut effects = Vec::new();
    actor
        .core
        .propose_batch(vec![vec![2]], None, 500, &mut effects)
        .unwrap();
    actor.drain_effects(500, &mut effects);
    let (reply, config) = mpsc::sync_channel(1);
    let learner = TcpListener::bind("127.0.0.1:0").unwrap();
    actor.handle_other_cmd(
        NodeCmd::ConfChange {
            change: ConfChange::AddLearner {
                node_id: 3,
                addr: learner.local_addr().unwrap(),
            },
            reply,
        },
        500,
        &mut effects,
    );
    actor.drain_effects(500, &mut effects);
    let (reply, read) = mpsc::sync_channel(1);
    actor.handle_other_cmd(NodeCmd::ReadIndex { reply }, 500, &mut effects);
    actor.drain_effects(500, &mut effects);
    assert_eq!(read.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(config.try_recv(), Err(mpsc::TryRecvError::Empty));
    group.pass([ack(3, 0, false)]);
    assert_eq!(group.node.commit_index(), 3);
    assert_eq!(read.try_recv(), Ok(Err(RaftError::StateMachineStopped(2))));
    assert_eq!(
        config.try_recv(),
        Ok(Err(RaftError::StateMachineStopped(2)))
    );
}

#[test]
fn healthy_member_keeps_later_committed_voter_when_applying_older_config() {
    for single_frame in [false, true] {
        let mut group = Group::new();
        let peers = [3, 4].map(|_| TcpListener::bind("127.0.0.1:0").unwrap());
        let learner = |cfg: &ClusterConfig, node_id: NodeId| {
            let addr = peers[node_id as usize - 3].local_addr().unwrap();
            cfg.apply_change(&ConfChange::AddLearner { node_id, addr })
                .unwrap()
        };
        let with_3 = learner(group.actor.core.config(), 3);
        let with_4 = learner(&with_3, 4);
        let voter_4 = with_4
            .apply_change(&ConfChange::PromoteLearner { node_id: 4 })
            .unwrap();
        let without_4 = voter_4
            .apply_change(&ConfChange::RemoveVoter { node_id: 4 })
            .unwrap();
        let entries = [with_3, with_4, voter_4, without_4]
            .iter()
            .zip(1..)
            .map(|(cfg, index)| entry(index, EntryKind::ConfChange, cfg.encode()))
            .collect::<Vec<_>>();
        if single_frame {
            group.pass([append(0, entries, 3)]);
        } else {
            let frames = entries
                .into_iter()
                .map(|e| {
                    let prev = e.index - 1;
                    let commit = if e.index >= 3 { 3 } else { 0 };
                    append(prev, vec![e], commit)
                })
                .collect::<Vec<_>>();
            group.pass(frames);
        }
        assert_eq!(group.node.stopped_at(), None, "single_frame={single_frame}");
        assert_eq!(group.node.commit_index(), 3, "single_frame={single_frame}");
        assert_eq!(group.node.applied_index(), 3, "single_frame={single_frame}");
        let registered = group.actor.transport.registered_peer_ids();
        assert!(
            registered.contains(&4),
            "single_frame={single_frame}, registered={registered:?}"
        );
        assert!(
            registered.contains(&3),
            "single_frame={single_frame}, registered={registered:?}"
        );

        group.pass([append(4, vec![], 4)]);
        let registered = group.actor.transport.registered_peer_ids();
        assert!(
            !registered.contains(&4),
            "single_frame={single_frame}, registered={registered:?}"
        );
        assert!(
            registered.contains(&3),
            "single_frame={single_frame}, registered={registered:?}"
        );
    }
}

#[test]
fn stopping_after_older_config_keeps_later_committed_voter() {
    let mut group = Group::new();
    let peers = [3, 4].map(|_| TcpListener::bind("127.0.0.1:0").unwrap());
    let learner = |cfg: &ClusterConfig, node_id: NodeId| {
        let addr = peers[node_id as usize - 3].local_addr().unwrap();
        cfg.apply_change(&ConfChange::AddLearner { node_id, addr })
            .unwrap()
    };
    let with_3 = learner(group.actor.core.config(), 3);
    let with_4 = learner(&with_3, 4);
    let voter_4 = with_4
        .apply_change(&ConfChange::PromoteLearner { node_id: 4 })
        .unwrap();
    let without_4 = voter_4
        .apply_change(&ConfChange::RemoveVoter { node_id: 4 })
        .unwrap();
    // Apply entry 1 (with_3), stop at entry 2 (Normal), leaving committed entries 3..=4
    // (adding and promoting voter 4) unapplied while entry 5 (without_4) is uncommitted.
    group.pass([
        append(
            0,
            vec![
                entry(1, EntryKind::ConfChange, with_3.encode()),
                entry(2, EntryKind::Normal, vec![2]),
                entry(3, EntryKind::ConfChange, with_4.encode()),
                entry(4, EntryKind::ConfChange, voter_4.encode()),
            ],
            4,
        ),
        append(
            4,
            vec![entry(5, EntryKind::ConfChange, without_4.encode())],
            4,
        ),
    ]);
    assert_eq!(group.node.stopped_at(), Some(2));
    assert_eq!(group.node.commit_index(), 4);
    assert_eq!(group.node.applied_index(), 1);
    let registered = group.actor.transport.registered_peer_ids();
    assert!(registered.contains(&4), "{registered:?}");
    assert!(registered.contains(&3), "{registered:?}");

    group.pass([append(5, vec![], 5)]);
    let registered = group.actor.transport.registered_peer_ids();
    assert!(!registered.contains(&4), "{registered:?}");
    assert!(registered.contains(&3), "{registered:?}");
}

#[test]
fn overwriting_uncommitted_readd_unregisters_removed_peer_healthy_and_stopped() {
    for stopped in [false, true] {
        let mut group = Group::new();
        let peer_3 = TcpListener::bind("127.0.0.1:0").unwrap();
        let with_3 = group
            .actor
            .core
            .config()
            .apply_change(&ConfChange::AddLearner {
                node_id: 3,
                addr: peer_3.local_addr().unwrap(),
            })
            .unwrap();
        let voter_3 = with_3
            .apply_change(&ConfChange::PromoteLearner { node_id: 3 })
            .unwrap();
        let without_3 = voter_3
            .apply_change(&ConfChange::RemoveVoter { node_id: 3 })
            .unwrap();
        let readd_3 = without_3
            .apply_change(&ConfChange::AddLearner {
                node_id: 3,
                addr: peer_3.local_addr().unwrap(),
            })
            .unwrap();
        // Entries 1..=2 add and promote peer 3; entry 3 optionally stops the state machine.
        let entry_3_payload = if stopped { vec![3] } else { vec![] };
        group.pass([append(
            0,
            vec![
                entry(1, EntryKind::ConfChange, with_3.encode()),
                entry(2, EntryKind::ConfChange, voter_3.encode()),
                entry(3, EntryKind::Normal, entry_3_payload),
            ],
            3,
        )]);
        assert_eq!(group.node.stopped_at(), stopped.then_some(3));
        assert!(
            group.actor.transport.registered_peer_ids().contains(&3),
            "stopped={stopped}"
        );

        // Append removal (entry 4) and uncommitted re-add (entry 5), then commit entry 4.
        // Peer 3's writer must stay while the effective configuration still contains 3.
        group.pass([append(
            3,
            vec![
                entry(4, EntryKind::ConfChange, without_3.encode()),
                entry(5, EntryKind::ConfChange, readd_3.encode()),
            ],
            4,
        )]);
        assert_eq!(group.node.commit_index(), 4, "stopped={stopped}");
        assert!(
            group.actor.transport.registered_peer_ids().contains(&3),
            "stopped={stopped}"
        );

        // A new leader in term 2 overwrites uncommitted entry 5 with its no-op.
        // Neither the committed nor the effective configuration contains peer 3 now,
        // so its writer must be unregistered without waiting for another ConfChange.
        group.pass([RaftRpc::AppendEntries {
            term: LeaderTerm(2),
            leader_id: 1,
            prev_log_index: 4,
            prev_log_term: TERM,
            entries: vec![LogEntry {
                index: 5,
                term: LeaderTerm(2),
                kind: EntryKind::Noop,
                payload: Vec::new(),
            }],
            leader_commit: 4,
            read_ctx: 0,
        }]);
        assert_eq!(group.node.commit_index(), 4, "stopped={stopped}");
        let registered = group.actor.transport.registered_peer_ids();
        assert!(
            !registered.contains(&3),
            "stopped={stopped}, registered={registered:?}"
        );
        assert!(
            registered.contains(&1),
            "stopped={stopped}, registered={registered:?}"
        );
    }
}
