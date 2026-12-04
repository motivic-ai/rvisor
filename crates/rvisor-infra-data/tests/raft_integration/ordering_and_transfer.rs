use super::*;

/// Many clients write to one queue and one counter while leadership is transferred and the new
/// leader is then killed. Every acknowledged write is in the final state exactly once, a write
/// whose outcome was unknown at most once, a refused write only through its retry, and each
/// client's messages come out in the order it put them.
#[test]
fn raft_3node_concurrent_writes_to_one_object_keep_order_and_acks_across_transfer_and_kill() {
    const WRITERS: usize = 8;

    #[derive(Default)]
    struct Outcome {
        acked: HashSet<u64>,
        unknown: HashSet<u64>,
        adds_acked: i64,
        adds_unknown: i64,
    }

    let mut cluster =
        RaftDataCluster::start_3node("one-object-order", WalDurability::InMemory, 1_000);
    let first = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("initial leader");
    let addrs: Vec<String> = cluster
        .replicas
        .values()
        .map(|r| r.client_addr.clone())
        .collect();
    let (queue, counter) = {
        let mut cli = cluster.replicas[&first].client();
        let queue = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "order", "q"))
            .expect("create queue")
            .object_id;
        let counter = cli
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "order", "c"))
            .expect("create counter")
            .object_id;
        (queue, counter)
    };

    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..WRITERS)
        .map(|w| {
            let addrs = addrs.clone();
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut out = Outcome::default();
                let mut at = w % addrs.len();
                let mut cli: Option<DataClient> = None;
                let mut i = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let Some(c) = cli.as_mut() else {
                        cli = DataClient::connect_str(&addrs[at]).ok();
                        if cli.is_none() {
                            at = (at + 1) % addrs.len();
                            thread::sleep(Duration::from_millis(5));
                        }
                        continue;
                    };
                    match c.queue_put_batch(queue, &[format!("{w}:{i}")], true) {
                        Ok(_) => {
                            out.acked.insert(i);
                            i += 1;
                        }
                        Err(DataError::NotLeader { leader_addr, .. }) => {
                            // Refused before it entered the log: the same message goes again.
                            at = addrs
                                .iter()
                                .position(|a| *a == leader_addr)
                                .unwrap_or((at + 1) % addrs.len());
                            cli = None;
                            thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Err(_) => {
                            out.unknown.insert(i);
                            i += 1;
                            at = (at + 1) % addrs.len();
                            cli = None;
                            continue;
                        }
                    }
                    match c.counter_add(counter, 1, true) {
                        Ok(_) => out.adds_acked += 1,
                        Err(DataError::NotLeader { .. }) => {}
                        Err(_) => {
                            out.adds_unknown += 1;
                            cli = None;
                        }
                    }
                }
                out
            })
        })
        .collect();

    thread::sleep(Duration::from_millis(400));
    let target = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != first)
        .expect("transfer target");
    cluster.replicas[&first]
        .raft_log
        .transfer_leadership(Some(target), Duration::from_secs(5))
        .expect("transfer leadership under load");
    thread::sleep(Duration::from_millis(400));
    let second = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("leader after the transfer");
    cluster.kill_node(second);
    let last = cluster
        .wait_for_leader(Duration::from_secs(10), Some(second))
        .expect("leader after the kill");
    thread::sleep(Duration::from_millis(400));
    stop.store(true, Ordering::Relaxed);
    let outcomes: Vec<Outcome> = writers
        .into_iter()
        .map(|h| h.join().expect("writer thread"))
        .collect();

    let mut cli = cluster.replicas[&last].client();
    let mut delivered: Vec<(usize, u64)> = Vec::new();
    loop {
        let batch = cli
            .queue_get(queue, "check", 256, 0, 600_000, false)
            .expect("drain the queue on the last leader");
        if batch.is_empty() {
            break;
        }
        for d in batch {
            let body = String::from_utf8(d.payload).expect("utf8 payload");
            let (w, i) = body.split_once(':').expect("writer:index");
            delivered.push((w.parse().expect("writer"), i.parse().expect("index")));
        }
    }

    let unique: HashSet<(usize, u64)> = delivered.iter().copied().collect();
    assert_eq!(
        unique.len(),
        delivered.len(),
        "a message is in the queue twice"
    );
    for (w, out) in outcomes.iter().enumerate() {
        let got: Vec<u64> = delivered
            .iter()
            .filter(|(dw, _)| *dw == w)
            .map(|&(_, i)| i)
            .collect();
        assert!(
            got.windows(2).all(|p| p[0] < p[1]),
            "writer {w}: messages out of the order they were put: {got:?}"
        );
        let got_set: HashSet<u64> = got.iter().copied().collect();
        let missing: Vec<&u64> = out.acked.difference(&got_set).collect();
        assert!(
            missing.is_empty(),
            "writer {w}: acknowledged messages missing: {missing:?}"
        );
        let stray: Vec<&u64> = got_set
            .iter()
            .filter(|i| !out.acked.contains(i) && !out.unknown.contains(i))
            .collect();
        assert!(
            stray.is_empty(),
            "writer {w}: messages never sent to completion: {stray:?}"
        );
        assert!(
            out.acked.len() >= 3,
            "writer {w} made no progress: {} acknowledged",
            out.acked.len()
        );
    }

    let adds_acked: i64 = outcomes.iter().map(|o| o.adds_acked).sum();
    let adds_unknown: i64 = outcomes.iter().map(|o| o.adds_unknown).sum();
    let value = cli.counter_get(counter, false).expect("counter_get");
    assert!(
        (adds_acked..=adds_acked + adds_unknown).contains(&value),
        "counter is {value}; {adds_acked} adds acknowledged, {adds_unknown} unknown"
    );
}

/// A stale read on a follower returns committed state. A linearizable read on the leader that
/// starts after it must not be behind it, although the leader's own object gets a pipelined write
/// only when the writer's thread reaches its turn.
#[test]
fn raft_3node_leader_read_is_never_behind_an_earlier_stale_read_on_a_follower() {
    const WRITERS: usize = 8;

    let cluster = RaftDataCluster::start_3node("read-not-behind", WalDurability::InMemory, 1_000);
    let leader = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("leader");
    let counter = cluster.replicas[&leader]
        .client()
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "reads", "c"))
        .expect("create counter")
        .object_id;
    cluster.wait_all_applied(
        cluster.replicas[&leader].raft.applied_index(),
        Duration::from_secs(10),
    );

    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..WRITERS)
        .map(|_| {
            let mut cli = cluster.replicas[&leader].client();
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut acked = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    cli.counter_add(counter, 1, true).expect("counter_add");
                    acked += 1;
                }
                acked
            })
        })
        .collect();

    // Two readers against each follower: a pair of reads is one chance to catch the leader
    // behind, and the window is the time a committed write waits for its turn on the leader.
    let checkers: Vec<_> = [1u64, 2, 3]
        .into_iter()
        .filter(|&id| id != leader)
        .flat_map(|id| [id, id])
        .map(|follower| {
            let mut on_follower = cluster.replicas[&follower].client();
            let mut on_leader = cluster.replicas[&leader].client();
            thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(3);
                let mut compared = 0u32;
                while Instant::now() < deadline {
                    let seen = on_follower
                        .counter_get(counter, true)
                        .expect("stale read on the follower");
                    let now = on_leader
                        .counter_get(counter, false)
                        .expect("linearizable read on the leader");
                    if now < seen {
                        return (compared, Some((seen, now)));
                    }
                    compared += 1;
                }
                (compared, None)
            })
        })
        .collect();
    let checked: Vec<(u32, Option<(i64, i64)>)> = checkers
        .into_iter()
        .map(|h| h.join().expect("reader thread"))
        .collect();
    stop.store(true, Ordering::Relaxed);
    let acked: u64 = writers
        .into_iter()
        .map(|h| h.join().expect("writer thread"))
        .sum();

    let behind: Vec<(i64, i64)> = checked.iter().filter_map(|&(_, b)| b).collect();
    assert!(
        behind.is_empty(),
        "(follower's stale read, leader's later linearizable read): {behind:?}"
    );
    let compared: u32 = checked.iter().map(|&(n, _)| n).sum();
    assert!(
        compared >= 40 && acked >= 100,
        "too little happened to mean anything: {compared} comparisons, {acked} adds"
    );
}

/// `CounterCas` decides on the applied value under the object's gate; an add to an unbounded
/// counter leaves the gate before it commits. A compare-and-set that looked at the value before
/// the adds submitted ahead of it were applied would succeed against a value that is gone and
/// overwrite those adds.
#[test]
fn raft_3node_counter_cas_racing_pipelined_adds_overwrites_no_add() {
    const ADDERS: usize = 6;
    const SWAPPERS: usize = 2;
    const STEP: i64 = 1_000_000;

    let cluster = RaftDataCluster::start_3node("cas-vs-adds", WalDurability::InMemory, 1_000);
    let leader = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("leader");
    let counter = cluster.replicas[&leader]
        .client()
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "cas", "c"))
        .expect("create counter")
        .object_id;

    // One swap that must succeed and one that must not, before anything races: the race below
    // may legitimately end without a successful swap.
    let mut cli = cluster.replicas[&leader].client();
    let seen = cli.counter_get(counter, false).expect("counter_get");
    let alone = cli
        .counter_cas(counter, seen, seen + STEP, true)
        .expect("counter_cas alone");
    assert!(alone.swapped, "a swap with no writer beside it");
    let seen = cli.counter_get(counter, false).expect("counter_get");
    cli.counter_add(counter, 1, true).expect("counter_add");
    let stale = cli
        .counter_cas(counter, seen, seen + STEP, true)
        .expect("counter_cas after an add");
    assert!(!stale.swapped, "a swap against a value an add has replaced");

    let stop = Arc::new(AtomicBool::new(false));
    let adders: Vec<_> = (0..ADDERS)
        .map(|_| {
            let mut cli = cluster.replicas[&leader].client();
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut adds = 0i64;
                while !stop.load(Ordering::Relaxed) {
                    cli.counter_add(counter, 1, true).expect("counter_add");
                    adds += 1;
                }
                adds
            })
        })
        .collect();
    let swappers: Vec<_> = (0..SWAPPERS)
        .map(|_| {
            let mut cli = cluster.replicas[&leader].client();
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut swaps = 0i64;
                while !stop.load(Ordering::Relaxed) {
                    let seen = cli.counter_get(counter, false).expect("counter_get");
                    let resp = cli
                        .counter_cas(counter, seen, seen + STEP, true)
                        .expect("counter_cas");
                    swaps += i64::from(resp.swapped);
                }
                swaps
            })
        })
        .collect();

    thread::sleep(Duration::from_millis(1_500));
    stop.store(true, Ordering::Relaxed);
    let raced_adds: i64 = adders
        .into_iter()
        .map(|h| h.join().expect("adder thread"))
        .sum();
    let raced_swaps: i64 = swappers
        .into_iter()
        .map(|h| h.join().expect("swapper thread"))
        .sum();
    let (adds, swaps) = (raced_adds + 1, raced_swaps + 1);

    let value = cluster.replicas[&leader]
        .client()
        .counter_get(counter, false)
        .expect("final counter_get");
    assert!(
        raced_adds >= 100,
        "too little happened to mean anything: {raced_adds} adds raced {raced_swaps} swaps"
    );
    assert_eq!(
        value,
        adds + swaps * STEP,
        "{adds} adds and {swaps} swaps of {STEP} were acknowledged"
    );
}

/// A `ReplicatedLog` with no snapshots and no queue of its own. It keeps what is proposed; the
/// test moves its term to stand for this node being elected again.
struct TermLog {
    term: AtomicU64,
    entries: std::sync::Mutex<Vec<CommittedEntry>>,
}

impl ReplicatedLog for TermLog {
    fn propose(&self, payload: Vec<u8>) -> Result<CommitReceipt, RaftError> {
        Ok(self.propose_batch(vec![payload])?.remove(0))
    }

    fn propose_batch(&self, payloads: Vec<Vec<u8>>) -> Result<Vec<CommitReceipt>, RaftError> {
        let term = self.leader_term();
        let mut entries = self.entries.lock().unwrap();
        Ok(payloads
            .into_iter()
            .map(|payload| {
                let index = entries.len() as u64 + 1;
                entries.push(CommittedEntry {
                    index,
                    term,
                    payload,
                });
                CommitReceipt {
                    index,
                    term,
                    response: Vec::new(),
                }
            })
            .collect())
    }

    fn read_index(&self) -> Result<u64, RaftError> {
        Ok(self.last_index())
    }

    fn replay_from(&self, from_index: u64) -> Result<Vec<CommittedEntry>, RaftError> {
        let entries = self.entries.lock().unwrap();
        Ok(entries
            .iter()
            .filter(|e| e.index >= from_index)
            .cloned()
            .collect())
    }

    fn leader_term(&self) -> LeaderTerm {
        LeaderTerm(self.term.load(Ordering::Acquire))
    }

    fn last_index(&self) -> u64 {
        self.entries.lock().unwrap().len() as u64
    }

    fn compact_up_to(&self, _up_to_index: u64) -> Result<(), RaftError> {
        Ok(())
    }

    fn add_learner(&self, _node_id: NodeId, _addr: SocketAddr) -> Result<u64, RaftError> {
        Err(RaftError::ConfChangeInProgress)
    }

    fn promote_learner(&self, _node_id: NodeId) -> Result<u64, RaftError> {
        Err(RaftError::ConfChangeInProgress)
    }

    fn remove_voter(&self, _node_id: NodeId) -> Result<u64, RaftError> {
        Err(RaftError::ConfChangeInProgress)
    }

    fn is_leader(&self) -> bool {
        true
    }

    fn leader_id(&self) -> Option<NodeId> {
        Some(1)
    }

    fn node_id(&self) -> NodeId {
        1
    }

    fn local_addr(&self) -> SocketAddr {
        "127.0.0.1:0".parse().unwrap()
    }

    fn shutdown(&self) {}
    fn kill(&self) {}
}

/// A log without snapshots keeps the service's objects when the node is elected again, so a
/// write through an object from an earlier term has to be accepted in the later one.
#[test]
fn replicated_log_without_snapshots_accepts_writes_through_objects_of_an_earlier_term() {
    let log = Arc::new(TermLog {
        term: AtomicU64::new(1),
        entries: std::sync::Mutex::new(Vec::new()),
    });
    let svc = Arc::new(
        DataService::from_replicated_log(
            DataServiceConfig::default(),
            Arc::clone(&log),
            HashMap::new(),
            Arc::new(MemoryStore::new()),
            Arc::new(ManualClock::new(1_000)) as Arc<dyn rvisor_infra_data::Clock>,
        )
        .expect("open DataService on a log without snapshots"),
    );
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .expect("bind DataServer")
        .spawn();
    let mut cli = DataClient::connect_str(&server.bound_addr().to_string()).expect("connect");

    let counter = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "terms", "c"))
        .expect("create counter")
        .object_id;
    assert_eq!(cli.counter_add(counter, 1, true).expect("add in term 1"), 1);

    log.term.store(2, Ordering::Release);
    assert_eq!(cli.counter_add(counter, 1, true).expect("add in term 2"), 2);
    assert_eq!(cli.counter_get(counter, false).expect("counter_get"), 2);
    server.shutdown();
}

/// A leadership transfer whose target cannot be reached is abandoned, and the leader goes on in
/// the same term. While it lasted, writes were refused before they entered the log; the writes
/// after it go through the same object in the same term. A refused write must leave nothing
/// behind that the log does not have: a refused put only a gap in sequence numbers, which the
/// next put's record carries, and a refused removal a message that is still delivered, once.
#[test]
fn raft_3node_writes_refused_during_an_abandoned_transfer_leave_the_queue_as_the_log_has_it() {
    let cluster =
        RaftDataCluster::start_3node("abandoned-transfer", WalDurability::InMemory, 1_000);
    let leader = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("leader");
    let mut others = [1u64, 2, 3].into_iter().filter(|&id| id != leader);
    let target = others.next().expect("transfer target");
    let witness = others.next().expect("third member");
    let mut cli = cluster.replicas[&leader].client();
    let queue = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "abandon", "q"))
        .expect("create queue")
        .object_id;
    let before: Vec<String> = (0..5).map(|i| format!("before-{i}")).collect();
    cli.queue_put_batch(queue, &before, true)
        .expect("puts before the transfer");
    let term = cluster.replicas[&leader].raft.leader_term();

    cluster.replicas[&target].raft.set_partitioned(true);
    let transfer = {
        let log = Arc::clone(&cluster.replicas[&leader].raft_log);
        thread::spawn(move || log.transfer_leadership(Some(target), Duration::from_millis(1_500)))
    };

    // Puts until one is refused: from then on the transfer is in progress.
    let mut early: Vec<String> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        assert!(
            Instant::now() < deadline,
            "no put was refused while the transfer ran"
        );
        let body = format!("early-{}", early.len());
        match cli.queue_put_batch(queue, &[body.as_str()], true) {
            Ok(_) => early.push(body),
            Err(DataError::NotLeader { .. }) => break,
            Err(other) => panic!("put during the transfer: {other:?}"),
        }
    }
    match cli.queue_get(queue, "reader", 1, 0, 60_000, true) {
        Err(DataError::NotLeader { .. }) => {}
        other => panic!("a removal during the transfer was not refused: {other:?}"),
    }

    let transferred = transfer.join().expect("transfer thread");
    assert!(
        transferred.is_err(),
        "a transfer to an unreachable member succeeded: {transferred:?}"
    );
    cluster.replicas[&target].raft.set_partitioned(false);
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(
        cluster.replicas[&leader].raft.leader_term(),
        term,
        "the leader's term moved; the writes below would not be in the term of the refused ones"
    );

    cli.queue_put_batch(queue, &["after-0", "after-1"], true)
        .expect("put after the transfer");
    let removed = cli
        .queue_get(queue, "reader", 1, 0, 60_000, true)
        .expect("removal after the transfer");
    let removed: Vec<&[u8]> = removed.iter().map(|d| d.payload.as_slice()).collect();
    assert_eq!(removed, vec![b"before-0".as_slice()]);

    let mut expected: Vec<String> = before[1..].to_vec();
    expected.extend(early);
    expected.extend(["after-0".to_owned(), "after-1".to_owned()]);

    // The leader's memory against the committed log as a follower has applied it.
    cluster.wait_all_applied(
        cluster.replicas[&leader].raft.applied_index(),
        Duration::from_secs(10),
    );
    let shape = |r: &rvisor_infra_data::QueuePeekResp| -> Vec<(u64, String)> {
        r.entries
            .iter()
            .map(|e| (e.seq, String::from_utf8_lossy(&e.preview).into_owned()))
            .collect()
    };
    let on_leader = shape(
        &cli.queue_peek(queue, None, 100, 64, false)
            .expect("peek on the leader"),
    );
    let on_follower = shape(
        &cluster.replicas[&witness]
            .client()
            .queue_peek(queue, None, 100, 64, true)
            .expect("stale peek on a follower"),
    );
    assert_eq!(on_leader, on_follower, "leader's memory, follower's log");
    let bodies: Vec<&str> = on_leader.iter().map(|(_, b)| b.as_str()).collect();
    assert_eq!(bodies, expected);
    let seqs: Vec<u64> = on_leader.iter().map(|&(seq, _)| seq).collect();
    let n = seqs.len();
    assert_eq!(
        seqs[n - 2],
        seqs[n - 3] + 2,
        "the refused put's sequence number belongs to no message: {seqs:?}"
    );

    let drained = cli
        .queue_get(queue, "reader", 100, 0, 60_000, true)
        .expect("drain");
    let drained: Vec<String> = drained
        .into_iter()
        .map(|d| String::from_utf8(d.payload).expect("utf8 payload"))
        .collect();
    assert_eq!(drained, expected);
}
