use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_infra_log::raft::{
    ClusterConfig, ConfChange, EntryKind, HardState, LogEntry, NodeId, PersistAck, PersistRequest,
    RaftCore, RaftCoreConfig, RaftEffect, RaftError, RaftRpc, RaftWal, RecoveredState, Role,
    Snapshot, WalDurability,
};
use rvisor_protocol::LeaderTerm;

use crate::harness::{SimSm, node_addr};

// --- Targeted Adversarial Regression Tests (Blockers #1, #2, #4) ---

/// Blocker #1 regression: Raft §6 4-node disjoint-quorum counterexample.
///
/// A newly elected leader MUST reject `propose_conf_change` until its current-term
/// `Noop` commit barrier is committed (`commit_index >= leader_noop_index`), even
/// when `last_config_index <= commit_index`.
#[test]
fn dst_blocker1_conf_change_rejected_before_current_term_noop_commit() {
    let cfg = ClusterConfig::voters_only((1..=4u64).map(|id| (id, node_addr(id))).collect());

    let mut nodes: BTreeMap<NodeId, RaftCore> = BTreeMap::new();
    for id in 1..=4u64 {
        let mut c = RaftCoreConfig::new(id);
        c.pre_vote = false;
        c.check_quorum = true;
        c.election_timeout_min_ms = 100;
        c.election_timeout_max_ms = 101;
        c.rng_seed = id;
        nodes.insert(
            id,
            RaftCore::new(c, cfg.clone(), RecoveredState::default(), 0),
        );
    }

    // Drive node 1 to win term 1 and commit its term-1 Noop at index 1 across {1, 2, 3}.
    let mut eff1 = Vec::new();
    nodes.get_mut(&1).unwrap().tick(200, &mut eff1);
    let mut rpcs_from_1 = Vec::new();
    for eff in eff1 {
        if let RaftEffect::Persist(req) = eff {
            let mut post = Vec::new();
            nodes.get_mut(&1).unwrap().on_persisted(
                PersistAck {
                    persist_id: req.persist_id,
                },
                200,
                &mut post,
            );
            for pe in post {
                if let RaftEffect::SendRpc { to, rpc } = pe {
                    rpcs_from_1.push((to, rpc));
                }
            }
        }
    }
    for (to, rpc) in rpcs_from_1 {
        if to == 2 || to == 3 {
            let mut feff = Vec::new();
            nodes.get_mut(&to).unwrap().handle_rpc(rpc, 200, &mut feff);
            for fe in feff {
                if let RaftEffect::Persist(req) = fe {
                    let mut resp_effs = Vec::new();
                    nodes.get_mut(&to).unwrap().on_persisted(
                        PersistAck {
                            persist_id: req.persist_id,
                        },
                        200,
                        &mut resp_effs,
                    );
                    for re in resp_effs {
                        if let RaftEffect::SendRpc { to: 1, rpc: r } = re {
                            let mut leff = Vec::new();
                            nodes.get_mut(&1).unwrap().handle_rpc(r, 200, &mut leff);
                            for le in leff {
                                if let RaftEffect::Persist(lreq) = le {
                                    let mut dummy = Vec::new();
                                    nodes.get_mut(&1).unwrap().on_persisted(
                                        PersistAck {
                                            persist_id: lreq.persist_id,
                                        },
                                        200,
                                        &mut dummy,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    assert_eq!(nodes[&1].role(), Role::Leader);
    assert_eq!(nodes[&1].current_term(), LeaderTerm(1));

    // Now elect node 2 in term 2 via votes from {2, 3, 4} (after lease expires at t=500).
    // Node 2 has `last_config_index == 0 <= commit_index == 0`, and immediately appends its
    // term-2 Noop at index 1 (NOT yet committed!).
    let mut eff2 = Vec::new();
    nodes.get_mut(&2).unwrap().tick(500, &mut eff2);
    let mut req_votes_from_2 = Vec::new();
    for eff in eff2 {
        if let RaftEffect::Persist(req) = eff {
            let mut post = Vec::new();
            nodes.get_mut(&2).unwrap().on_persisted(
                PersistAck {
                    persist_id: req.persist_id,
                },
                500,
                &mut post,
            );
            for pe in post {
                if let RaftEffect::SendRpc { to, rpc } = pe {
                    req_votes_from_2.push((to, rpc));
                }
            }
        }
    }
    let mut noop_rpcs = Vec::new();
    for (to, rpc) in req_votes_from_2 {
        if to == 3 || to == 4 {
            let mut feff = Vec::new();
            nodes.get_mut(&to).unwrap().handle_rpc(rpc, 500, &mut feff);
            for fe in feff {
                if let RaftEffect::Persist(req) = fe {
                    let mut resp_effs = Vec::new();
                    nodes.get_mut(&to).unwrap().on_persisted(
                        PersistAck {
                            persist_id: req.persist_id,
                        },
                        500,
                        &mut resp_effs,
                    );
                    for re in resp_effs {
                        if let RaftEffect::SendRpc { to: 2, rpc: r } = re {
                            let mut leff = Vec::new();
                            nodes.get_mut(&2).unwrap().handle_rpc(r, 500, &mut leff);
                            for le in leff {
                                match le {
                                    RaftEffect::Persist(lreq) => {
                                        let mut dummy = Vec::new();
                                        nodes.get_mut(&2).unwrap().on_persisted(
                                            PersistAck {
                                                persist_id: lreq.persist_id,
                                            },
                                            500,
                                            &mut dummy,
                                        );
                                    }
                                    RaftEffect::BroadcastRpc { targets, rpc: brpc } => {
                                        for t in targets {
                                            noop_rpcs.push((t, brpc.clone()));
                                        }
                                    }
                                    RaftEffect::SendRpc { to: t, rpc: srpc } => {
                                        noop_rpcs.push((t, srpc));
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let leader2 = nodes.get_mut(&2).unwrap();
    assert_eq!(leader2.role(), Role::Leader);
    assert_eq!(leader2.current_term(), LeaderTerm(2));
    assert_eq!(
        leader2.commit_index(),
        0,
        "term-2 Noop must not be committed yet"
    );

    // BEFORE term-2 Noop commits: proposing RemoveVoter(1) MUST be rejected with ConfChangeInProgress!
    let mut cc_effs = Vec::new();
    let res =
        leader2.propose_conf_change(ConfChange::RemoveVoter { node_id: 1 }, 500, &mut cc_effs);
    assert_eq!(
        res,
        Err(RaftError::ConfChangeInProgress),
        "leader MUST reject ConfChange before committing its current-term Noop barrier"
    );
    assert!(cc_effs.is_empty());

    // Now deliver node 2's term-2 Noop to followers 3 & 4 so quorum commits index 1.
    for (to, rpc) in noop_rpcs {
        if to == 3 || to == 4 {
            let mut feff = Vec::new();
            nodes.get_mut(&to).unwrap().handle_rpc(rpc, 505, &mut feff);
            for fe in feff {
                if let RaftEffect::Persist(req) = fe {
                    let mut resp_effs = Vec::new();
                    nodes.get_mut(&to).unwrap().on_persisted(
                        PersistAck {
                            persist_id: req.persist_id,
                        },
                        505,
                        &mut resp_effs,
                    );
                    for re in resp_effs {
                        if let RaftEffect::SendRpc { to: 2, rpc: r } = re {
                            let mut leff = Vec::new();
                            nodes.get_mut(&2).unwrap().handle_rpc(r, 505, &mut leff);
                        }
                    }
                }
            }
        }
    }

    assert!(
        nodes[&2].commit_index() >= 1,
        "term-2 Noop must now be committed"
    );
    let mut cc_effs_ok = Vec::new();
    let res_ok = nodes.get_mut(&2).unwrap().propose_conf_change(
        ConfChange::RemoveVoter { node_id: 1 },
        510,
        &mut cc_effs_ok,
    );
    assert!(
        res_ok.is_ok(),
        "ConfChange must succeed once current-term Noop has committed, got {res_ok:?}"
    );
}

/// Blocker #2 regression: Election Safety on duplicate `RequestVote` before `voted_for`
/// (or a higher term for a denied vote) is persisted to WAL. Votes arrive after the
/// start-up window in which a fresh core refuses them.
#[test]
fn dst_blocker2_duplicate_request_vote_before_hard_state_durable_no_split_vote() {
    let cfg = ClusterConfig::voters_only((1..=3u64).map(|id| (id, node_addr(id))).collect());

    // Start node 2 with `term = 1, voted_for = None` ALREADY durable on disk!
    // (This is the exact scenario where `persisted_term == current_term` already holds
    // while `voted_for` transitions `None -> Some(1)` with an in-flight WAL persist.)
    let durable_before = RecoveredState {
        hard_state: HardState {
            term: LeaderTerm(1),
            voted_for: None,
        },
        snapshot: None,
        entries: Vec::new(),
    };
    let mut core_cfg = RaftCoreConfig::new(2);
    core_cfg.pre_vote = false;
    core_cfg.check_quorum = true;
    core_cfg.rng_seed = 2;

    let mut node2 = RaftCore::new(core_cfg.clone(), cfg.clone(), durable_before.clone(), 0);

    // 1. First RequestVote from candidate 1 in term 1 -> enqueues Persist(term=1, voted_for=Some(1))
    //    and MUST NOT emit RequestVoteResp yet.
    let rv1 = RaftRpc::RequestVote {
        term: LeaderTerm(1),
        candidate_id: 1,
        last_log_index: 0,
        last_log_term: LeaderTerm(0),
        force: false,
    };
    let mut eff1 = Vec::new();
    node2.handle_rpc(rv1.clone(), 200, &mut eff1);
    assert!(
        !eff1.iter().any(|e| matches!(e, RaftEffect::SendRpc { .. })),
        "first RequestVote must defer response until voted_for is durable"
    );
    let persist_id_1 = eff1
        .iter()
        .find_map(|e| match e {
            RaftEffect::Persist(req) => Some(req.persist_id),
            _ => None,
        })
        .expect("must emit Persist for voted_for=Some(1)");

    // 2. Duplicate RequestVote from candidate 1 arrives BEFORE `on_persisted`!
    //    MUST NOT send `RequestVoteResp { vote_granted: true }` early!
    let mut eff_dup = Vec::new();
    node2.handle_rpc(rv1, 202, &mut eff_dup);
    assert!(
        !eff_dup
            .iter()
            .any(|e| matches!(e, RaftEffect::SendRpc { .. })),
        "duplicate RequestVote BEFORE voted_for is durable MUST NOT emit early RequestVoteResp!"
    );

    // 3. Also verify crash BEFORE `on_persisted` preserves Election Safety: restarting from
    //    `durable_before` still has `voted_for = None`, and zero vote_granted RPC was ever sent!
    let mut crashed_restarted = RaftCore::new(core_cfg.clone(), cfg.clone(), durable_before, 20);
    let mut eff_other = Vec::new();
    crashed_restarted.handle_rpc(
        RaftRpc::RequestVote {
            term: LeaderTerm(1),
            candidate_id: 3,
            last_log_index: 0,
            last_log_term: LeaderTerm(0),
            force: false,
        },
        220,
        &mut eff_other,
    );
    assert!(
        !eff_other
            .iter()
            .any(|e| matches!(e, RaftEffect::SendRpc { .. })),
        "restarted node must persist vote for candidate 3 before replying"
    );

    // 4. On the non-crashed node2, once `on_persisted(persist_id_1)` fires, BOTH deferred
    //    responses are released safely after durability!
    let mut eff_ack = Vec::new();
    node2.on_persisted(
        PersistAck {
            persist_id: persist_id_1,
        },
        205,
        &mut eff_ack,
    );
    let granted_count = eff_ack
        .iter()
        .filter(|e| {
            matches!(
                e,
                RaftEffect::SendRpc {
                    to: 1,
                    rpc: RaftRpc::RequestVoteResp {
                        term: LeaderTerm(1),
                        from: 2,
                        vote_granted: true,
                    },
                }
            )
        })
        .count();
    assert_eq!(
        granted_count, 2,
        "both original and duplicate RequestVoteResp must release strictly after durability"
    );

    // 5. Denied RequestVote carrying an unpersisted higher term MUST also be deferred!
    //    Give node2 a log entry at (1, term=1) so a stale-log candidate in term 2 is denied.
    let with_log = RecoveredState {
        hard_state: HardState {
            term: LeaderTerm(1),
            voted_for: Some(1),
        },
        snapshot: None,
        entries: vec![LogEntry {
            index: 1,
            term: LeaderTerm(1),
            kind: EntryKind::Normal,
            payload: b"x".to_vec(),
        }],
    };
    let mut node2_log = RaftCore::new(core_cfg, cfg, with_log, 0);
    let stale_rv = RaftRpc::RequestVote {
        term: LeaderTerm(2),
        candidate_id: 3,
        last_log_index: 0,
        last_log_term: LeaderTerm(0),
        force: false,
    };
    let mut eff_deny1 = Vec::new();
    node2_log.handle_rpc(stale_rv.clone(), 210, &mut eff_deny1);
    assert!(
        !eff_deny1
            .iter()
            .any(|e| matches!(e, RaftEffect::SendRpc { .. })),
        "denied RequestVote bumping term 1->2 must wait for WAL persist"
    );
    let mut eff_deny2 = Vec::new();
    node2_log.handle_rpc(stale_rv, 211, &mut eff_deny2);
    assert!(
        !eff_deny2
            .iter()
            .any(|e| matches!(e, RaftEffect::SendRpc { .. })),
        "duplicate denied RequestVote carrying unpersisted higher term 2 must ALSO be deferred"
    );
}

/// Blocker #4 regression: end-to-end `RaftWal` + `RaftCore` recovery when crashing
/// strictly between `raft.snap` rename and `raft.wal` rotation with a conflicting old WAL.
#[test]
fn dst_blocker4_crash_between_snap_rename_and_wal_rotate_recovers_cleanly() {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "rvisor-dst-blocker4-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    struct DirCleanup(PathBuf);
    impl Drop for DirCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = DirCleanup(dir.clone());

    let cfg = ClusterConfig::voters_only((1..=3u64).map(|id| (id, node_addr(id))).collect());

    // Step 1: Write old-term WAL entries 1..=5 in term 1 into `dir/raft.wal`.
    {
        let (mut wal, _) = RaftWal::open_and_recover(&dir, WalDurability::Fdatasync).unwrap();
        wal.apply_persist_group(&[PersistRequest {
            persist_id: 1,
            hard_state: Some(HardState {
                term: LeaderTerm(1),
                voted_for: Some(1),
            }),
            truncate_after: None,
            entries: (1..=5u64)
                .map(|i| LogEntry {
                    index: i,
                    term: LeaderTerm(1),
                    kind: EntryKind::Normal,
                    payload: format!("stale-{i}").into_bytes(),
                })
                .collect(),
            snapshot: None,
            snapshot_suffix: Vec::new(),
        }])
        .unwrap();
    }

    // Step 2: Produce a valid `raft.snap` at (index=3, term=2) with HardState (term=4, None)
    // in a sibling dir, then copy ONLY `raft.snap` into `dir` to simulate crashing between
    // `raft.snap` rename and `raft.wal` rotation!
    let snap_src_dir = dir.join("snap-src");
    let snap = Snapshot {
        last_included_index: 3,
        last_included_term: LeaderTerm(2),
        config: cfg.clone(),
        data: SimSm::default().encode_snapshot().into(),
    };
    {
        let (mut src_wal, _) =
            RaftWal::open_and_recover(&snap_src_dir, WalDurability::Fdatasync).unwrap();
        src_wal
            .apply_persist_group(&[PersistRequest {
                persist_id: 1,
                hard_state: Some(HardState {
                    term: LeaderTerm(4),
                    voted_for: None,
                }),
                truncate_after: None,
                entries: Vec::new(),
                snapshot: Some(snap.clone()),
                snapshot_suffix: Vec::new(),
            }])
            .unwrap();
    }
    fs::copy(snap_src_dir.join("raft.snap"), dir.join("raft.snap")).unwrap();

    // Step 3: Recover `RaftWal` + construct `RaftCore`.
    let (mut wal, recovered) = RaftWal::open_and_recover(&dir, WalDurability::Fdatasync).unwrap();
    assert_eq!(recovered.hard_state.term, LeaderTerm(4));
    assert_eq!(recovered.hard_state.voted_for, None);
    assert!(
        recovered.entries.is_empty(),
        "conflicting old-term WAL entries 4..=5 MUST be discarded"
    );

    let mut core = RaftCore::new(RaftCoreConfig::new(2), cfg, recovered, 0);
    assert_eq!(core.current_term(), LeaderTerm(4));
    assert_eq!(core.snapshot_index(), 3);
    assert_eq!(core.last_log_index(), 3);

    // Step 4: Append entry 4 from the new term-4 leader and verify it persists & recovers cleanly.
    let mut effects = Vec::new();
    core.handle_rpc(
        RaftRpc::AppendEntries {
            term: LeaderTerm(4),
            leader_id: 1,
            prev_log_index: 3,
            prev_log_term: LeaderTerm(2),
            leader_commit: 4,
            read_ctx: 0,
            entries: vec![LogEntry {
                index: 4,
                term: LeaderTerm(4),
                kind: EntryKind::Normal,
                payload: b"fresh-entry-4".to_vec(),
            }],
        },
        10,
        &mut effects,
    );
    for eff in effects {
        if let RaftEffect::Persist(req) = eff {
            wal.apply_persist_group(&[req]).unwrap();
        }
    }
    drop(wal);

    let (_, recovered2) = RaftWal::open_and_recover(&dir, WalDurability::Fdatasync).unwrap();
    assert_eq!(recovered2.hard_state.term, LeaderTerm(4));
    assert_eq!(recovered2.entries.len(), 1);
    assert_eq!(recovered2.entries[0].index, 4);
    assert_eq!(recovered2.entries[0].term, LeaderTerm(4));
    assert_eq!(recovered2.entries[0].payload, b"fresh-entry-4");
}
