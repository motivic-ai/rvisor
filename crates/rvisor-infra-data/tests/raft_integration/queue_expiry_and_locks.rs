use super::*;

#[test]
fn raft_3node_queue_max_wait_failover_preserves_expiry_and_replicates_drops() {
    let mut cluster =
        RaftDataCluster::start_3node("queue-max-wait-failover", WalDurability::Fdatasync, 50_000);
    let old_leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("initial leader");

    let mut cli = cluster.replicas[&old_leader_id].client();
    let queue = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "app", "mw"))
        .unwrap()
        .object_id;

    // Put two messages with max_wait_ms = 1_000 (expire at 51_000) and one unlimited message.
    cli.queue_put_batch_with_max_wait(
        queue,
        &[b"exp-1".as_slice(), b"exp-2".as_slice()],
        1_000,
        true,
    )
    .unwrap();
    cli.queue_put_batch_with_max_wait(queue, &[b"keep".as_slice()], 0, true)
        .unwrap();

    // Advance 700 ms (before expiry at 51_000), then kill the leader.
    cluster.clock.advance_ms(700);
    let st = cli.queue_stats(queue).unwrap();
    assert_eq!((st.queued, st.total_expired), (3, 0));

    drop(cli);
    cluster.kill_node(old_leader_id);
    let new_leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), Some(old_leader_id))
        .expect("new leader elected");

    let mut cli = cluster.replicas[&new_leader_id].client();
    let st = cli.queue_stats(queue).unwrap();
    assert_eq!((st.queued, st.total_expired), (3, 0));

    // Advance only 300 ms more to reach the original 51_000 expiry (NOT restarted from 50_700!).
    cluster.clock.advance_ms(300);
    let st = cli.queue_stats(queue).unwrap();
    assert_eq!((st.queued, st.total_expired), (1, 2));

    // Wait for background tick on the leader to commit WAL_CMD_QUEUE_EXPIRE_SEQS BEFORE any
    // durable get/put/ack could piggyback it, so the replicated state machine drops exp-1/exp-2
    // strictly via tick_reaper while "keep" remains queued.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let sm_st = cluster.replicas[&new_leader_id]
            .raft
            .query_state(move |sm| sm_queue_stats(sm, queue))
            .expect("query_state");
        if sm_st.queued == 1 && sm_st.total_expired == 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "replicated state machine did not drop expired messages after tick: {sm_st:?}"
        );
        thread::sleep(Duration::from_millis(25));
    }

    // Only "keep" is delivered; exp-1 and exp-2 are never delivered.
    let got = cli.queue_get(queue, "c1", 10, 0, 500, true).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].payload, b"keep");

    // Both leader and replicated state machine count each expired message once (no double count).
    let st = cli.queue_stats(queue).unwrap();
    assert_eq!((st.queued, st.total_acked, st.total_expired), (0, 1, 2));
    let sm_final = cluster.replicas[&new_leader_id]
        .raft
        .query_state(move |sm| sm_queue_stats(sm, queue))
        .expect("query_state final");
    assert_eq!(
        (
            sm_final.queued,
            sm_final.total_acked,
            sm_final.total_expired
        ),
        (0, 1, 2)
    );
}

#[test]
fn raft_3node_queue_max_wait_uncommitted_local_expiry_on_leader_death_and_stale_follower() {
    let mut cluster = RaftDataCluster::start_3node(
        "queue-max-wait-uncommitted",
        WalDurability::Fdatasync,
        60_000,
    );
    let old_leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("initial leader");

    let mut cli = cluster.replicas[&old_leader_id].client();
    let queue = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "app", "mw-die"))
        .unwrap()
        .object_id;

    cli.queue_put_batch_with_max_wait(queue, &[b"e1".as_slice(), b"e2".as_slice()], 500, true)
        .unwrap();
    cli.queue_put_batch_with_max_wait(queue, &[b"survive".as_slice()], 0, true)
        .unwrap();
    let put_commit = cluster.replicas[&old_leader_id].raft.commit_index();
    cluster.wait_all_applied(put_commit, Duration::from_secs(5));

    // Check follower FLAG_STALE_OK before expiry.
    let followers: Vec<NodeId> = cluster
        .replicas
        .keys()
        .copied()
        .filter(|&id| id != old_leader_id)
        .collect();
    assert_eq!(followers.len(), 2);
    {
        let mut fcli = cluster.replicas[&followers[0]].client();
        let fst = stale_queue_stats(&mut fcli, queue);
        assert_eq!((fst.queued, fst.total_expired), (3, 0));
    }

    // Kill both followers so the old leader has no quorum and CANNOT commit any
    // WAL_CMD_QUEUE_EXPIRE_SEQS record.
    for &fid in &followers {
        cluster.kill_node(fid);
    }

    // Advance past the 500 ms wait and expire e1/e2 locally on the old leader via FLAG_STALE_OK.
    cluster.clock.set_ms(60_500);
    let local_st = stale_queue_stats(&mut cli, queue);
    assert_eq!((local_st.queued, local_st.total_expired), (1, 2));

    // Confirm the replicated state machine STILL holds all 3 messages (expiry not committed).
    let sm_before = cluster.replicas[&old_leader_id]
        .raft
        .query_state(move |sm| sm_queue_stats(sm, queue))
        .expect("query_state before leader death");
    assert_eq!((sm_before.queued, sm_before.total_expired), (3, 0));

    // Kill the old leader before its expiry record can ever commit, and restart the two followers.
    drop(cli);
    cluster.kill_node(old_leader_id);
    for &fid in &followers {
        cluster.restart_node(fid);
    }

    let new_leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), Some(old_leader_id))
        .expect("new leader elected from restarted followers");
    let survivor_follower_id = followers
        .iter()
        .copied()
        .find(|&id| id != new_leader_id)
        .unwrap();

    // New leader restores e1/e2 with their original expire_at_ms (60_500), immediately treats
    // them as expired, and counts each once (total_expired == 2).
    let mut new_cli = cluster.replicas[&new_leader_id].client();
    let st = new_cli.queue_stats(queue).unwrap();
    assert_eq!((st.queued, st.total_expired), (1, 2));

    // Wait for background tick on the new leader to replicate WAL_CMD_QUEUE_EXPIRE_SEQS to both
    // the leader's and follower's state machines.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let l_sm = cluster.replicas[&new_leader_id]
            .raft
            .query_state(move |sm| sm_queue_stats(sm, queue))
            .expect("leader query_state");
        let f_sm = cluster.replicas[&survivor_follower_id]
            .raft
            .query_state(move |sm| sm_queue_stats(sm, queue))
            .expect("follower query_state");
        if l_sm.queued == 1
            && l_sm.total_expired == 2
            && f_sm.queued == 1
            && f_sm.total_expired == 2
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "state machines did not converge after tick: leader={l_sm:?} follower={f_sm:?}"
        );
        thread::sleep(Duration::from_millis(25));
    }

    // Neither leader nor FLAG_STALE_OK follower double-counts after the drop record commits.
    let st_after = new_cli.queue_stats(queue).unwrap();
    assert_eq!((st_after.queued, st_after.total_expired), (1, 2));
    let mut fcli = cluster.replicas[&survivor_follower_id].client();
    let fst_after = stale_queue_stats(&mut fcli, queue);
    assert_eq!((fst_after.queued, fst_after.total_expired), (1, 2));

    // Only "survive" is delivered.
    let got = new_cli.queue_get(queue, "c1", 10, 0, 500, true).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].payload, b"survive");
}

#[test]
fn raft_lock_wait_expiry_returns_lock_contended_and_proposal_timeout_returns_timeout() {
    use rvisor_infra_data::{FLAG_DURABLE, StatusCode};

    let mut cluster = RaftDataCluster::start_3node_configured(
        "lock-wait-vs-propose-timeout",
        WalDurability::InMemory,
        10_000,
        |rcfg| {
            rcfg.default_timeout = Duration::from_millis(1000);
            rcfg.check_quorum_timeout_ms = 10_000;
        },
    );
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("leader elected");
    let mut cli = cluster.replicas[&leader_id].client();

    let send_raw_lock_acquire = |c: &mut DataClient,
                                 object_id: u64,
                                 holder_id: &str,
                                 mode: LockMode,
                                 ttl_ms: u64,
                                 wait_ms: u32|
     -> (RawFrameHeader, Vec<u8>) {
        let mut w = BinWriter::new();
        w.write_u64(object_id);
        w.write_str(holder_id);
        w.write_u8(mode as u8);
        w.write_u64(ttl_ms);
        w.write_u32(wait_ms);
        c.send_pipelined(Opcode::LockAcquire, FLAG_DURABLE, w.as_slice())
            .expect("send raw LockAcquire");
        c.flush().expect("flush raw LockAcquire");
        c.read_raw_unvalidated()
            .expect("read raw LockAcquire reply")
            .expect("expected raw reply frame")
    };

    // 1. Wait expiry on 3-node Raft leader returns LockContended (status 7), and the original
    //    holder keeps the lock afterwards (verified across Lock, RLock, and RWLock).
    let lk = cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            "raft-lock",
            "excl",
        ))
        .unwrap();
    let held = cli
        .lock_acquire(lk.object_id, "holder-a", LockMode::Exclusive, 60_000, 0)
        .unwrap();

    let err = cli
        .lock_acquire(lk.object_id, "holder-b", LockMode::Exclusive, 60_000, 35)
        .unwrap_err();
    assert_eq!(err.status_code(), StatusCode::LockContended);
    assert!(!err.outcome_unknown());
    assert!(
        matches!(
            err,
            DataError::LockContended { current_token, .. } if current_token == held.fencing_token
        ),
        "expected LockContended on Raft leader wait expiry, got {err:?}"
    );
    let (raw_hdr, _) = send_raw_lock_acquire(
        &mut cli,
        lk.object_id,
        "holder-raw",
        LockMode::Exclusive,
        60_000,
        25,
    );
    assert_eq!(raw_hdr.status, StatusCode::LockContended as u16);

    // Original holder MUST still hold the lock cleanly.
    let chk = cli
        .lock_check(lk.object_id, "holder-a", held.fencing_token)
        .expect("holder-a must still hold lock after waiter's wait expired");
    assert_eq!(chk.fencing_token, held.fencing_token);

    // RLock and RWLock wait expiry on Raft leader also return LockContended (status 7).
    let rlk = cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::RLock,
            "raft-lock",
            "reent",
        ))
        .unwrap();
    let r_held = cli
        .lock_acquire(rlk.object_id, "r-a", LockMode::Reentrant, 60_000, 0)
        .unwrap();
    let r_err = cli
        .lock_acquire(rlk.object_id, "r-b", LockMode::Reentrant, 60_000, 30)
        .unwrap_err();
    assert_eq!(r_err.status_code(), StatusCode::LockContended);
    assert!(!r_err.outcome_unknown());
    assert!(matches!(
        r_err,
        DataError::LockContended { current_token, .. } if current_token == r_held.fencing_token
    ));

    let rw = cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::RWLock,
            "raft-lock",
            "rw",
        ))
        .unwrap();
    let rw_held = cli
        .lock_acquire(rw.object_id, "reader-a", LockMode::Shared, 60_000, 0)
        .unwrap();
    let rw_err = cli
        .lock_acquire(rw.object_id, "writer-b", LockMode::Exclusive, 60_000, 30)
        .unwrap_err();
    assert_eq!(rw_err.status_code(), StatusCode::LockContended);
    assert!(!rw_err.outcome_unknown());
    assert!(matches!(
        rw_err,
        DataError::LockContended { current_token, .. } if current_token == rw_held.fencing_token
    ));

    // Release Lock so it is uncontended before forcing a proposal timeout.
    cli.lock_release(lk.object_id, "holder-a", held.fencing_token)
        .unwrap();

    // 2. Kill both followers so the leader loses quorum while still believing it leads
    //    (check_quorum_timeout_ms = 10s >> default_timeout = 1s). An uncontended LockAcquire
    //    now proposes to Raft and times out -> MUST return ambiguous status 16 (Timeout).
    let followers: Vec<NodeId> = cluster
        .replicas
        .keys()
        .copied()
        .filter(|&id| id != leader_id)
        .collect();
    assert_eq!(followers.len(), 2);
    for fid in followers {
        cluster.kill_node(fid);
    }

    let prop_err = cli
        .lock_acquire(lk.object_id, "holder-c", LockMode::Exclusive, 60_000, 0)
        .unwrap_err();
    assert_eq!(
        prop_err.status_code(),
        StatusCode::Timeout,
        "expected status 16 (Timeout) on Raft proposal timeout, got {prop_err:?}"
    );
    assert!(prop_err.outcome_unknown());

    let (raw_to_hdr, _) = send_raw_lock_acquire(
        &mut cli,
        lk.object_id,
        "holder-d",
        LockMode::Exclusive,
        60_000,
        0,
    );
    assert_eq!(
        raw_to_hdr.status,
        StatusCode::Timeout as u16,
        "expected raw status 16 (Timeout) on Raft proposal timeout"
    );
}
