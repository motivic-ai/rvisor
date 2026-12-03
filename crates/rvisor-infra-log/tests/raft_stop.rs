#![forbid(unsafe_code)]

use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, EntryKind, LogEntry, RAFT_FRAME_HEADER_LEN, RaftConfig,
    RaftError, RaftFrameHeader, RaftNode, RaftRpc, ReplicatedLog, StateMachine, WalDurability,
    read_raft_frame, write_raft_frame,
};
use rvisor_protocol::LeaderTerm;

const LIMIT: Duration = Duration::from_secs(5);

#[derive(Default, Clone)]
struct Probe {
    rejects_ff: Arc<AtomicBool>,
    calls: Arc<Mutex<Vec<u64>>>,
}

#[derive(Default)]
struct Machine {
    probe: Probe,
    stopped: Option<u64>,
}

impl StateMachine for Machine {
    fn apply(&mut self, index: u64, _: LeaderTerm, payload: &[u8]) -> Vec<u8> {
        self.probe.calls.lock().unwrap().push(index);
        if payload == [0xff] && self.probe.rejects_ff.load(Ordering::Relaxed) {
            self.stopped = Some(index);
        }
        Vec::new()
    }

    fn on_leader_noop(&mut self, _: LeaderTerm) {
        assert!(self.stopped.is_none(), "no-op delivered after stop");
    }

    fn stopped_at(&self) -> Option<u64> {
        self.stopped
    }

    fn encode_snapshot(&self) -> Result<Vec<u8>, String> {
        assert!(self.stopped.is_none());
        Ok(vec![1])
    }

    fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), String> {
        if bytes != [1] {
            return Err("unknown snapshot".into());
        }
        self.stopped = None;
        Ok(())
    }
}

fn wait(description: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !condition() {
        assert!(Instant::now() < deadline, "{description}");
        thread::sleep(Duration::from_millis(2));
    }
}

struct Replica {
    node: RaftNode<Machine>,
    probe: Probe,
}

fn cluster(voters: u64, learners: u64) -> (Vec<Replica>, usize) {
    let bounds: Vec<_> = (1..=voters + learners)
        .map(|id| (id, BoundRaftNode::bind_ephemeral().unwrap()))
        .collect();
    let membership = ClusterConfig {
        voters: (1..=voters).collect(),
        learners: (voters + 1..=voters + learners).collect(),
        addrs: bounds.iter().map(|(id, b)| (*id, b.addr)).collect(),
    };
    let replicas: Vec<_> = bounds
        .into_iter()
        .map(|(id, bound)| {
            let mut cfg = RaftConfig::new(id, membership.clone(), WalDurability::InMemory, None);
            cfg.lease_reads = true;
            let sm = Machine::default();
            let probe = sm.probe.clone();
            Replica {
                node: RaftNode::spawn(cfg, sm, Some(bound)).unwrap(),
                probe,
            }
        })
        .collect();
    wait("no leader with an applied no-op", || {
        replicas
            .iter()
            .any(|r| r.node.is_leader() && r.node.applied_index() > 0)
    });
    let leader = replicas.iter().position(|r| r.node.is_leader()).unwrap();
    (replicas, leader)
}

#[test]
fn raft_stop_applied_prefix_and_calls() {
    let (replicas, l) = cluster(3, 0);
    let leader = &replicas[l].node;
    let stopped = &replicas[(l + 1) % 3];
    let healthy = &replicas[(l + 2) % 3].node;
    stopped.probe.rejects_ff.store(true, Ordering::Relaxed);
    let good = leader.propose(vec![1]).unwrap().index;
    let n = good + 1;
    let batch = leader
        .propose_batch(vec![vec![0xff], vec![2], vec![3]])
        .unwrap();
    wait("follower did not stop", || {
        stopped.node.stopped_at() == Some(n)
    });
    wait("healthy voter did not apply the batch", || {
        healthy.applied_index() == batch[2].index
    });
    healthy.set_partitioned(true);
    let end = leader.propose(vec![4]).unwrap().index;
    wait("stopped voter did not commit the suffix", || {
        stopped.node.commit_index() == end
    });
    assert_eq!(stopped.node.applied_index(), n - 1);
    assert_eq!(*stopped.probe.calls.lock().unwrap(), [good, n]);
    assert_eq!(
        stopped.node.compact_up_to(end),
        Err(RaftError::StateMachineStopped(n))
    );
    healthy.set_partitioned(false);
    wait("healthy voter did not apply through the end", || {
        healthy.applied_index() == end
    });
    assert_eq!(leader.applied_index(), end);
}

#[test]
fn raft_stop_transfer_to_healthy_voter() {
    let (replicas, l) = cluster(3, 0);
    let leader = &replicas[l].node;
    let mut followers = replicas
        .iter()
        .filter(|r| r.node.node_id() != leader.node_id());
    let stopped = followers.next().unwrap();
    let healthy = followers.next().unwrap();
    stopped.probe.rejects_ff.store(true, Ordering::Relaxed);
    let n = leader.propose(vec![0xff]).unwrap().index;
    wait("follower did not stop", || {
        stopped.node.stopped_at() == Some(n)
    });
    let id = stopped.node.node_id();
    wait("leader still counts the stopped voter as caught up", || {
        !leader.is_learner_caught_up(id, 0)
    });
    let err = leader.transfer_leadership(Some(id), LIMIT).unwrap_err();
    assert!(
        matches!(err, RaftError::InvalidConfig(ref s) if s.contains("stopped")),
        "{err}"
    );
    assert_eq!(
        leader.transfer_leadership(None, LIMIT).unwrap(),
        healthy.node.node_id()
    );
    let end = healthy.node.propose(vec![2]).unwrap().index;
    wait("stopped voter did not replicate the new term", || {
        stopped.node.commit_index() == end
    });
    assert_eq!(stopped.node.applied_index(), n - 1);
}

#[test]
fn raft_stop_learner_cannot_be_promoted() {
    let (replicas, _) = cluster(1, 1);
    let leader = &replicas[0].node;
    let learner = &replicas[1];
    let good = leader.propose(vec![1]).unwrap().index;
    leader.wait_learner_caught_up(2, good, LIMIT).unwrap();
    learner.probe.rejects_ff.store(true, Ordering::Relaxed);
    let n = leader.propose(vec![0xff]).unwrap().index;
    let end = leader.propose(vec![2]).unwrap().index;
    wait("learner did not commit past the stop", || {
        learner.node.stopped_at() == Some(n) && learner.node.commit_index() == end
    });
    wait("leader still reports stopped learner caught up", || {
        !leader.is_learner_caught_up(2, good)
    });
    assert!(!leader.is_learner_caught_up(2, n));
    assert!(!leader.is_learner_caught_up(2, end));
    assert_eq!(
        leader.wait_learner_caught_up(2, n, Duration::from_millis(50)),
        Err(RaftError::Timeout)
    );
    let err = leader.promote_learner(2).unwrap_err();
    assert!(
        matches!(err, RaftError::InvalidConfig(ref s) if s.contains("stopped")),
        "{err}"
    );
    assert!(leader.membership().unwrap().is_learner(2));
}

#[test]
fn raft_stop_waiting_proposal_and_reads() {
    let (replicas, _) = cluster(1, 0);
    let leader = &replicas[0].node;
    wait("leader did not acquire lease", || leader.has_lease());
    replicas[0].probe.rejects_ff.store(true, Ordering::Relaxed);
    let n = leader.applied_index() + 1;
    let err = RaftError::StateMachineStopped(n);
    assert_eq!(leader.propose(vec![0xff]), Err(err.clone()));
    assert_eq!(leader.stopped_at(), Some(n));
    assert_eq!(leader.applied_index(), n - 1);
    assert_eq!(leader.commit_index(), n);
    assert_eq!(leader.propose(vec![1]), Err(err.clone()));
    assert_eq!(leader.read_index(), Err(err.clone()));
    assert_eq!(leader.linearizable_query(|_| ()), Err(err.clone()));
    assert_eq!(leader.query_state(|_| ()), Err(err));
    assert!(!leader.has_lease());
}

fn append(prev: u64, entries: Vec<LogEntry>, ctx: u64) -> RaftRpc {
    RaftRpc::AppendEntries {
        term: LeaderTerm(1),
        leader_id: 1,
        prev_log_index: prev,
        prev_log_term: LeaderTerm(u64::from(prev != 0)),
        leader_commit: prev + entries.len() as u64,
        read_ctx: ctx,
        entries,
    }
}

fn entry(index: u64, byte: u8) -> LogEntry {
    LogEntry {
        index,
        term: LeaderTerm(1),
        kind: EntryKind::Normal,
        payload: vec![byte],
    }
}

#[test]
fn raft_stop_snapshot_and_heartbeat_flag() {
    let peer = TcpListener::bind("127.0.0.1:0").unwrap();
    peer.set_nonblocking(true).unwrap();
    let bound = BoundRaftNode::bind_ephemeral().unwrap();
    let membership = ClusterConfig {
        voters: vec![1],
        learners: vec![2],
        addrs: vec![(1, peer.local_addr().unwrap()), (2, bound.addr)],
    };
    let cfg = RaftConfig::new(2, membership.clone(), WalDurability::InMemory, None);
    let sm = Machine::default();
    let probe = sm.probe.clone();
    probe.rejects_ff.store(true, Ordering::Relaxed);
    let follower = RaftNode::spawn(cfg, sm, Some(bound)).unwrap();
    let mut input = TcpStream::connect_timeout(&follower.local_addr(), LIMIT).unwrap();
    input.set_write_timeout(Some(LIMIT)).unwrap();
    write_raft_frame(&mut input, &append(0, vec![entry(1, 0xff)], 1)).unwrap();
    wait("follower did not stop at 1", || {
        follower.stopped_at() == Some(1)
    });
    let mut reply = None;
    wait("no follower reply connection", || {
        reply = peer.accept().ok();
        reply.is_some()
    });
    let mut reply = reply.unwrap().0;
    reply.set_read_timeout(Some(LIMIT)).unwrap();
    write_raft_frame(&mut input, &append(1, vec![], 2)).unwrap();
    assert!(matches!(
        read_raft_frame(&mut reply).unwrap(),
        RaftRpc::AppendEntriesResp { read_ctx: 1, .. }
    ));
    let heartbeat = read_raft_frame(&mut reply).unwrap();
    assert!(
        matches!(
            heartbeat,
            RaftRpc::AppendEntriesResp {
                read_ctx: 2,
                success: true,
                match_index: 1,
                stopped: true,
                ..
            }
        ),
        "{heartbeat:?}"
    );
    write_raft_frame(&mut input, &append(1, vec![entry(2, 2)], 3)).unwrap();
    wait("follower did not commit past its stop", || {
        follower.commit_index() == 2
    });
    assert!(matches!(
        read_raft_frame(&mut reply).unwrap(),
        RaftRpc::AppendEntriesResp {
            read_ctx: 3,
            match_index: 2,
            stopped: true,
            ..
        }
    ));
    assert_eq!(follower.applied_index(), 0);
    write_raft_frame(
        &mut input,
        &RaftRpc::InstallSnapshot {
            term: LeaderTerm(1),
            leader_id: 1,
            last_included_index: 4,
            last_included_term: LeaderTerm(1),
            config: membership,
            offset: 0,
            done: true,
            data: vec![1],
        },
    )
    .unwrap();
    wait("snapshot did not end the stop", || {
        follower.applied_index() == 4
            && follower.stopped_at().is_none()
            && follower.snapshot_index() == 4
    });
    assert_eq!(*probe.calls.lock().unwrap(), [1]);
    write_raft_frame(&mut input, &append(4, vec![entry(5, 5)], 4)).unwrap();
    assert!(matches!(
        read_raft_frame(&mut reply).unwrap(),
        RaftRpc::InstallSnapshotResp { success: true, .. }
    ));
    assert!(matches!(
        read_raft_frame(&mut reply).unwrap(),
        RaftRpc::AppendEntriesResp {
            read_ctx: 4,
            stopped: false,
            ..
        }
    ));
    wait("new append did not apply", || follower.applied_index() == 5);
    assert_eq!(*probe.calls.lock().unwrap(), [1, 5]);
}

#[test]
fn raft_stop_reply_codec() {
    for stopped in [false, true] {
        let rpc = RaftRpc::AppendEntriesResp {
            term: LeaderTerm(2),
            from: 3,
            success: true,
            match_index: 4,
            conflict_term: LeaderTerm(5),
            conflict_index: 6,
            read_ctx: 7,
            stopped,
        };
        let frame = rpc.encode_frame().unwrap();
        let header = RaftFrameHeader::decode(&frame[..RAFT_FRAME_HEADER_LEN]).unwrap();
        let payload = &frame[RAFT_FRAME_HEADER_LEN..];
        assert_eq!(payload.len(), 50);
        assert_eq!(payload[49], u8::from(stopped));
        for offset in [16, 49] {
            let mut invalid = payload.to_vec();
            invalid[offset] = 2;
            assert!(
                RaftRpc::decode_payload(header.msg_type, &invalid).is_err(),
                "accepted 2 at offset {offset}"
            );
        }
        assert_eq!(read_raft_frame(&mut frame.as_slice()).unwrap(), rpc);
        assert!(RaftRpc::decode_payload(header.msg_type, &payload[..49]).is_err());
    }
}

#[test]
fn raft_stop_leader_auto_transfers_to_healthy_voter() {
    let (replicas, l) = cluster(3, 0);
    let old_leader_id = replicas[l].node.node_id();
    replicas[l].probe.rejects_ff.store(true, Ordering::Relaxed);

    let n = replicas[l].node.applied_index() + 1;
    let err = replicas[l].node.propose(vec![0xff]).unwrap_err();
    assert_eq!(err, RaftError::StateMachineStopped(n));
    assert_eq!(replicas[l].node.stopped_at(), Some(n));

    wait(
        "stopped leader did not automatically transfer leadership",
        || {
            replicas
                .iter()
                .any(|r| r.node.is_leader() && r.node.node_id() != old_leader_id)
        },
    );

    let new_leader = replicas
        .iter()
        .find(|r| r.node.is_leader() && r.node.node_id() != old_leader_id)
        .unwrap();
    assert_eq!(new_leader.node.stopped_at(), None);
    let end = new_leader.node.propose(vec![42]).unwrap().index;
    assert_eq!(new_leader.node.applied_index(), end);
    wait("stopped old leader did not commit new proposal", || {
        replicas[l].node.commit_index() >= end
    });
    assert_eq!(replicas[l].node.applied_index(), n - 1);
}

#[test]
fn raft_stop_leader_auto_transfers_to_lagging_healthy_voter() {
    let (replicas, l) = cluster(3, 0);
    let lagging = (l + 1) % 3;
    let other_stopped = (l + 2) % 3;
    let lagging_id = replicas[lagging].node.node_id();

    // Partition the healthy voter so it falls behind by several entries.
    replicas[lagging].node.set_partitioned(true);
    for b in 1..=5u8 {
        replicas[l].node.propose(vec![b]).unwrap();
    }

    // Stop BOTH the leader and the caught-up follower at the same entry.
    replicas[l].probe.rejects_ff.store(true, Ordering::Relaxed);
    replicas[other_stopped]
        .probe
        .rejects_ff
        .store(true, Ordering::Relaxed);
    let n = replicas[l].node.applied_index() + 1;
    assert_eq!(
        replicas[l].node.propose(vec![0xff]),
        Err(RaftError::StateMachineStopped(n))
    );
    wait("other follower did not stop", || {
        replicas[other_stopped].node.stopped_at() == Some(n)
    });

    // Heal the lagging healthy voter: the stopped leader must catch it up and transfer to it.
    replicas[lagging].node.set_partitioned(false);
    wait(
        "lagging healthy voter did not catch up and become leader",
        || replicas[lagging].node.is_leader() && replicas[lagging].node.applied_index() >= n,
    );
    assert_eq!(replicas[lagging].node.node_id(), lagging_id);
    assert_eq!(replicas[lagging].node.stopped_at(), None);
    let end = replicas[lagging].node.propose(vec![77]).unwrap().index;
    assert_eq!(replicas[lagging].node.applied_index(), end);
}

#[test]
fn raft_stop_elected_stopped_leader_auto_transfers_to_healthy_voter() {
    let (replicas, l) = cluster(3, 0);
    let stopped_follower = (l + 1) % 3;
    let healthy_follower = (l + 2) % 3;

    // Partition the healthy follower so the stopped follower ends up with a strictly longer log.
    replicas[healthy_follower].node.set_partitioned(true);
    replicas[stopped_follower]
        .probe
        .rejects_ff
        .store(true, Ordering::Relaxed);
    let n = replicas[l].node.propose(vec![0xff]).unwrap().index;
    wait("stopped follower did not stop", || {
        replicas[stopped_follower].node.stopped_at() == Some(n)
    });

    // Kill the old leader and heal the healthy follower: only the stopped follower has an
    // up-to-date log, so it must win the election, replicate to the healthy follower, and then
    // automatically transfer leadership to it.
    replicas[l].node.kill();
    replicas[healthy_follower].node.set_partitioned(false);

    wait(
        "healthy follower did not receive automatic leadership transfer from elected stopped leader",
        || replicas[healthy_follower].node.is_leader(),
    );
    assert_eq!(replicas[healthy_follower].node.stopped_at(), None);
    let end = replicas[healthy_follower]
        .node
        .propose(vec![99])
        .unwrap()
        .index;
    assert_eq!(replicas[healthy_follower].node.applied_index(), end);
}

#[test]
fn raft_stop_all_voters_stopped_no_ping_pong() {
    let (replicas, l) = cluster(3, 0);
    let initial_term = replicas[l].node.leader_term();
    for r in &replicas {
        r.probe.rejects_ff.store(true, Ordering::Relaxed);
    }
    let n = replicas[l].node.applied_index() + 1;
    let err = replicas[l].node.propose(vec![0xff]).unwrap_err();
    assert!(
        matches!(
            err,
            RaftError::StateMachineStopped(idx) if idx == n
        ),
        "unexpected propose error: {err:?}"
    );
    wait("all voters did not stop with a stable leader", || {
        replicas.iter().all(|r| r.node.stopped_at() == Some(n))
            && replicas.iter().any(|r| r.node.is_leader())
    });

    // While entry `n` is still propagating, at most `voters - 1` (2) transfers can race before
    // every voter applies `n` and stops. Once every voter has stopped, leadership must remain
    // completely stable with zero ping-pong.
    let leader_idx = replicas.iter().position(|r| r.node.is_leader()).unwrap();
    let leader_id = replicas[leader_idx].node.node_id();
    let term_before = replicas[leader_idx].node.leader_term();
    assert!(
        term_before.0 <= initial_term.0 + 2,
        "unexpected extra elections while all voters stopped: initial={initial_term:?}, now={term_before:?}"
    );

    thread::sleep(Duration::from_millis(600));
    assert!(
        replicas[leader_idx].node.is_leader(),
        "stopped leader should retain leadership when every voter is stopped"
    );
    assert_eq!(replicas[leader_idx].node.leader_id(), Some(leader_id));
    assert_eq!(
        replicas[leader_idx].node.leader_term(),
        term_before,
        "term must not advance (no leadership ping-pong when all voters are stopped)"
    );
}
