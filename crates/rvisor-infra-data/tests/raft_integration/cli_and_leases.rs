use super::*;

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn kill(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    fn is_running(&mut self) -> bool {
        self.0
            .as_mut()
            .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

struct CliNode {
    child: ChildGuard,
    client_addr: String,
    stderr_path: PathBuf,
}

/// Three `rvisor-infra-data --node-id` processes on ephemeral ports that find each other through
/// `@<addr-file>` peer specs.
struct CliCluster {
    nodes: Vec<CliNode>,
    _temp_dir: TempDirGuard,
}

impl CliCluster {
    fn start(label: &str) -> Self {
        let temp_dir = TempDirGuard::new(label);
        let dir = temp_dir.path();
        let file = |id: u64, kind: &str| dir.join(format!("node-{id}.{kind}"));
        let ids = [1u64, 2, 3];
        let mut children = Vec::new();
        for &id in &ids {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-data"));
            cmd.arg("--node-id")
                .arg(id.to_string())
                .arg("--state-dir")
                .arg(dir.join(format!("state-{id}")))
                .arg("--durability")
                .arg("fdatasync")
                .arg("--region")
                .arg("us-east")
                .arg("--addr-file")
                .arg(file(id, "addr"))
                .arg("--raft-addr-file")
                .arg(file(id, "raft"));
            for &peer in ids.iter().filter(|&&p| p != id) {
                cmd.arg("--raft-peer").arg(format!(
                    "{peer}=@{},@{}",
                    file(peer, "raft").display(),
                    file(peer, "addr").display()
                ));
            }
            let stderr_path = file(id, "stderr");
            let stderr = fs::File::create(&stderr_path).expect("create stderr log");
            let child = cmd
                .stdout(Stdio::null())
                .stderr(stderr)
                .spawn()
                .expect("spawn rvisor-infra-data --node-id");
            children.push((ChildGuard(Some(child)), stderr_path));
        }

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut nodes = Vec::new();
        for (id, (mut child, stderr_path)) in ids.into_iter().zip(children) {
            let client_addr = loop {
                if let Ok(s) = fs::read_to_string(file(id, "addr"))
                    && !s.trim().is_empty()
                {
                    break s.trim().to_owned();
                }
                assert!(
                    child.is_running() && Instant::now() < deadline,
                    "node {id} did not publish its addr file: {}",
                    fs::read_to_string(&stderr_path).unwrap_or_default()
                );
                thread::sleep(Duration::from_millis(10));
            };
            nodes.push(CliNode {
                child,
                client_addr,
                stderr_path,
            });
        }
        Self {
            nodes,
            _temp_dir: temp_dir,
        }
    }

    fn addrs(&self) -> Vec<String> {
        self.nodes.iter().map(|n| n.client_addr.clone()).collect()
    }

    fn stderr_dump(&self) -> String {
        self.nodes
            .iter()
            .map(|n| fs::read_to_string(&n.stderr_path).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n---\n")
    }
}

/// Client that follows `NotLeader` redirects and walks the member list when a node is gone.
///
/// Only `NotLeader` (rejected before anything was applied) and connect failures are retried;
/// any other error after a request was sent is returned, so non-idempotent ops are never resent.
struct FailoverClient {
    addrs: Vec<String>,
    target: String,
    conn: Option<DataClient>,
}

impl FailoverClient {
    fn new(addrs: Vec<String>) -> Self {
        let target = addrs[0].clone();
        Self {
            addrs,
            target,
            conn: None,
        }
    }

    fn rotate(&mut self) {
        let pos = self.addrs.iter().position(|a| *a == self.target);
        let next = pos.map_or(0, |p| (p + 1) % self.addrs.len());
        self.target = self.addrs[next].clone();
        self.conn = None;
    }

    fn call<T>(
        &mut self,
        mut op: impl FnMut(&mut DataClient) -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            assert!(Instant::now() < deadline, "no Raft leader reachable");
            if self.conn.is_none() {
                match DataClient::connect_str(&self.target) {
                    Ok(c) => {
                        c.set_timeouts(
                            Some(Duration::from_secs(10)),
                            Some(Duration::from_secs(10)),
                        )
                        .expect("set client timeouts");
                        self.conn = Some(c);
                    }
                    Err(_) => {
                        self.rotate();
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                }
            }
            match op(self.conn.as_mut().expect("connected")) {
                Err(DataError::NotLeader { leader_addr, .. }) => {
                    if leader_addr.is_empty() || leader_addr == self.target {
                        self.rotate();
                        thread::sleep(Duration::from_millis(20));
                    } else {
                        self.target = leader_addr;
                        self.conn = None;
                    }
                }
                Err(err) => {
                    self.rotate();
                    return Err(err);
                }
                Ok(v) => return Ok(v),
            }
        }
    }

    /// Retry an idempotent op through any error until it succeeds.
    fn call_idempotent<T>(
        &mut self,
        mut op: impl FnMut(&mut DataClient) -> Result<T, DataError>,
    ) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match self.call(&mut op) {
                Ok(v) => return v,
                Err(err) => {
                    assert!(
                        Instant::now() < deadline,
                        "idempotent op kept failing: {err}"
                    );
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
}

#[derive(Default)]
struct WriterLog {
    counter_sent: i64,
    counter_acked: i64,
    ring_sent: u64,
    ring_acked: Vec<(u64, Vec<u8>)>,
}

#[test]
fn raft_cli_three_process_leader_kill_failover() {
    let mut cluster = CliCluster::start("cli-failover");
    let mut cli = FailoverClient::new(cluster.addrs());

    let ctr = cli.call_idempotent(|c| {
        c.create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "app", "hits"))
    });
    let ring = cli.call_idempotent(|c| {
        c.create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "app", "events"))
    });
    let lock = cli.call_idempotent(|c| {
        c.create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "app", "mutex"))
    });
    let old_leader = cli.target.clone();
    let old_idx = cluster
        .nodes
        .iter()
        .position(|n| n.client_addr == old_leader)
        .expect("leader is a cluster member");

    // A follower rejects writes with NotLeader naming the leader's client address.
    let follower = cluster
        .addrs()
        .into_iter()
        .find(|a| *a != old_leader)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut fc = DataClient::connect_str(&follower).expect("connect follower");
        match fc.counter_add(ctr.object_id, 1, true) {
            Err(DataError::NotLeader { leader_addr, .. }) if leader_addr == old_leader => break,
            Err(DataError::NotLeader { .. }) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            other => panic!("expected NotLeader -> {old_leader} from follower, got {other:?}"),
        }
    }

    // Session "keep" is heartbeated and closed on the new leader; "lapse" must expire there.
    let new_ephemeral = |cli: &mut FailoverClient, sid: u64, delta: i64| {
        let obj = cli
            .call(|c| {
                c.create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Counter, "app", sid))
            })
            .expect("create session-ephemeral counter")
            .object_id;
        cli.call(|c| c.counter_add(obj, delta, false))
            .expect("write session-ephemeral counter");
        obj
    };
    let (keep_sid, _) = cli
        .call(|c| c.open_session(120_000, "keep"))
        .expect("open session keep");
    let keep_obj = new_ephemeral(&mut cli, keep_sid, 7);
    let lapse_opened = Instant::now();
    let (lapse_sid, _) = cli
        .call(|c| c.open_session(LAPSE_TTL_MS, "lapse"))
        .expect("open session lapse");
    let lapse_obj = new_ephemeral(&mut cli, lapse_sid, 1);

    let t1 = acquire_lock(&mut cli, lock.object_id, "holder-1");
    release_lock(&mut cli, lock.object_id, "holder-1", t1);
    let holder2_sent = Instant::now();
    let t2 = acquire_lock(&mut cli, lock.object_id, "holder-2");
    let mut tokens = vec![t1, t2];

    let stop = Arc::new(AtomicBool::new(false));
    let log = Arc::new(std::sync::Mutex::new(WriterLog::default()));
    let writer = {
        let stop = Arc::clone(&stop);
        let log = Arc::clone(&log);
        let addrs = cluster.addrs();
        let (ctr_id, ring_id) = (ctr.object_id, ring.object_id);
        thread::spawn(move || {
            let mut wc = FailoverClient::new(addrs);
            let mut n = 0u64;
            while !stop.load(Ordering::Relaxed) {
                // Without FLAG_DURABLE a Raft write must still be proposed, not applied locally.
                let durable = n.is_multiple_of(2);
                log.lock().unwrap().counter_sent += 1;
                if wc.call(|c| c.counter_add(ctr_id, 1, durable)).is_ok() {
                    log.lock().unwrap().counter_acked += 1;
                }
                let payload = format!("event-{n}").into_bytes();
                n += 1;
                log.lock().unwrap().ring_sent += 1;
                if let Ok(r) = wc.call(|c| c.ring_append_batch(ring_id, &[&payload], durable)) {
                    log.lock().unwrap().ring_acked.push((r.first_seq, payload));
                }
            }
        })
    };

    let wait_acked = |cluster: &CliCluster, at_least: i64, what: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while log.lock().unwrap().counter_acked < at_least {
            assert!(
                Instant::now() < deadline,
                "{what}: writer stalled\n{}",
                cluster.stderr_dump()
            );
            thread::sleep(Duration::from_millis(10));
        }
    };
    wait_acked(&cluster, 50, "before kill");
    cluster.nodes[old_idx].child.kill();
    let acked_at_kill = log.lock().unwrap().counter_acked;
    wait_acked(&cluster, acked_at_kill + 50, "after kill");
    stop.store(true, Ordering::Relaxed);
    writer.join().expect("writer thread");
    let log = std::mem::take(&mut *log.lock().unwrap());

    let total = cli.call_idempotent(|c| c.counter_get(ctr.object_id, false));
    eprintln!(
        "counter: sent={} acked={} acked_at_kill={acked_at_kill} value={total}; ring: sent={} acked={}",
        log.counter_sent,
        log.counter_acked,
        log.ring_sent,
        log.ring_acked.len()
    );
    assert_ne!(cli.target, old_leader, "a new leader serves the cluster");
    assert!(
        log.counter_acked <= total && total <= log.counter_sent,
        "counter {total} outside [acked {}, sent {}]",
        log.counter_acked,
        log.counter_sent
    );

    let mut items = HashMap::new();
    let mut from = 0u64;
    loop {
        let resp = cli.call_idempotent(|c| c.ring_fetch(ring.object_id, "audit", from, 0, 0, 0));
        for it in resp.items {
            items.insert(it.seq, it.payload);
        }
        if resp.next_seq >= resp.tail_seq {
            break;
        }
        from = resp.next_seq;
    }
    assert!(items.len() as u64 <= log.ring_sent);
    let distinct: HashSet<&Vec<u8>> = items.values().collect();
    assert_eq!(distinct.len(), items.len(), "duplicate ring payloads");
    for (seq, payload) in &log.ring_acked {
        assert_eq!(
            items.get(seq),
            Some(payload),
            "acknowledged ring append at seq {seq} lost"
        );
    }

    assert_eq!(cli.call_idempotent(|c| c.counter_get(keep_obj, false)), 7);
    cli.call_idempotent(|c| c.heartbeat_session(keep_sid, 0));
    let lapse_val = cli.call(|c| c.counter_get(lapse_obj, false));
    assert!(
        Instant::now() >= lapse_opened + Duration::from_millis(LAPSE_TTL_MS) || lapse_val == Ok(1),
        "live session's ephemeral counter lost at failover: {lapse_val:?}"
    );
    cli.call_idempotent(|c| c.close_session(keep_sid));
    wait_not_found(&mut cli, keep_obj, "closed session's ephemeral counter");
    wait_not_found(&mut cli, lapse_obj, "lapsed session's ephemeral counter");
    assert!(
        cli.call(|c| c.heartbeat_session(lapse_sid, 0)).is_err(),
        "lapsed session still accepts heartbeats"
    );

    // holder-2's lease survives the failover: the new leader refuses holder-3 while it is live.
    let holder2_live_until = holder2_sent + Duration::from_millis(LOCK_TTL_MS);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match cli.call(|c| {
            c.lock_acquire(
                lock.object_id,
                "holder-3",
                LockMode::Exclusive,
                LOCK_TTL_MS,
                0,
            )
        }) {
            Err(DataError::LockContended { current_token, .. }) => {
                assert_eq!(current_token, t2);
                break;
            }
            Ok(g) => panic!("holder-3 granted token {} over holder-2", g.fencing_token),
            Err(err) => {
                assert!(
                    Instant::now() < deadline,
                    "holder-3 acquire kept failing: {err}"
                );
                thread::sleep(Duration::from_millis(20));
            }
        }
        assert!(
            Instant::now() < holder2_live_until,
            "holder-2's lease expired before the new leader answered"
        );
    }
    release_lock(&mut cli, lock.object_id, "holder-2", t2);
    let t3 = acquire_lock(&mut cli, lock.object_id, "holder-3");
    tokens.push(t3);
    assert!(
        tokens.windows(2).all(|w| w[0] < w[1]),
        "fencing tokens not strictly monotonic: {tokens:?}"
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match cli.call(|c| c.lock_check(lock.object_id, "holder-2", t2)) {
            Err(DataError::LockTaken { current_token, .. }) => {
                assert_eq!(current_token, t3);
                break;
            }
            Err(_) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            other => panic!("stale holder-2 check: {other:?}"),
        }
    }
}

/// A follower's local session table goes stale once it stops replaying; on taking over it must
/// sync before reaping, or it closes a session that later heartbeats kept alive.
#[test]
fn raft_cli_new_leader_reaps_only_after_sync() {
    let mut cluster = CliCluster::start("cli-reap-sync");
    let mut cli = FailoverClient::new(cluster.addrs());
    // The followers must replay the session while it still has its short TTL, and the first
    // heartbeat must land before that TTL runs out; on a slow host, start over with a new session.
    let mut attempts = 0;
    let (sid, obj, leader) = loop {
        attempts += 1;
        assert!(
            attempts <= 5,
            "session lapsed before its first heartbeat {attempts} times"
        );
        let opened = Instant::now();
        let (sid, _) = cli
            .call(|c| c.open_session(2_000, "test"))
            .expect("open session");
        let obj = cli
            .call(|c| {
                c.create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Counter, "app", sid))
            })
            .expect("create session-ephemeral counter")
            .object_id;
        cli.call(|c| c.counter_add(obj, 4, true))
            .expect("write session-ephemeral counter");
        let leader = cli.target.clone();
        for addr in cluster.addrs().into_iter().filter(|a| *a != leader) {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut fc = DataClient::connect_str(&addr).expect("connect follower");
            while fc.counter_get(obj, true) != Ok(4) {
                assert!(Instant::now() < deadline, "follower {addr} never caught up");
                thread::sleep(Duration::from_millis(20));
            }
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        let alive = loop {
            match cli.call(|c| c.heartbeat_session(sid, 30_000)) {
                Ok(_) => break true,
                Err(DataError::NotFound(_)) => {
                    assert!(
                        opened.elapsed() >= Duration::from_millis(2_000),
                        "session reaped {:?} after open, before its TTL",
                        opened.elapsed()
                    );
                    break false;
                }
                Err(err) => {
                    assert!(
                        Instant::now() < deadline,
                        "first heartbeat kept failing: {err}"
                    );
                    thread::sleep(Duration::from_millis(20));
                }
            }
        };
        if alive {
            break (sid, obj, leader);
        }
    };
    let until = Instant::now() + Duration::from_millis(3_500);
    while Instant::now() < until {
        cli.call_idempotent(|c| c.heartbeat_session(sid, 30_000));
        thread::sleep(Duration::from_millis(200));
    }
    let idx = cluster
        .nodes
        .iter()
        .position(|n| n.client_addr == leader)
        .expect("leader is a cluster member");
    cluster.nodes[idx].child.kill();
    thread::sleep(Duration::from_millis(2_500));

    cli.call_idempotent(|c| c.heartbeat_session(sid, 30_000));
    assert_eq!(cli.call_idempotent(|c| c.counter_get(obj, false)), 4);
    assert_ne!(cli.target, leader);
}

const LOCK_TTL_MS: u64 = 120_000;
const LAPSE_TTL_MS: u64 = 5_000;

fn wait_not_found(cli: &mut FailoverClient, obj: u64, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match cli.call(|c| c.counter_get(obj, false)) {
            Err(DataError::NotFound(_)) => return,
            other => assert!(Instant::now() < deadline, "{what} never reaped: {other:?}"),
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Acquire a free lock for `holder`, resending only after an ambiguous failure and recognising
/// a grant that an earlier ambiguous attempt committed.
fn acquire_lock(cli: &mut FailoverClient, obj: u64, holder: &str) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        assert!(
            Instant::now() < deadline,
            "{holder} never acquired the lock"
        );
        match cli.call(|c| c.lock_acquire(obj, holder, LockMode::Exclusive, LOCK_TTL_MS, 0)) {
            Ok(g) => return g.fencing_token,
            Err(DataError::LockContended { current_token, .. }) => {
                cli.call(|c| c.lock_check(obj, holder, current_token))
                    .unwrap_or_else(|err| panic!("{holder} contended on a free lock: {err}"));
                return current_token;
            }
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn release_lock(cli: &mut FailoverClient, obj: u64, holder: &str, token: u64) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut ambiguous = false;
    loop {
        match cli.call(|c| c.lock_release(obj, holder, token)) {
            Ok(_) => return,
            Err(DataError::LockNotHeld(_) | DataError::LockTaken { .. }) if ambiguous => return,
            Err(err @ (DataError::LockNotHeld(_) | DataError::LockTaken { .. })) => {
                panic!("{holder} release rejected: {err}")
            }
            Err(err) => {
                assert!(
                    Instant::now() < deadline,
                    "{holder} release kept failing: {err}"
                );
                ambiguous = true;
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// Stub `ReplicatedLog` that claims leadership during `check_leader()` and returns a scripted
/// `RaftError` from `propose` / `propose_batch` so we can verify `RaftDataLog::append` error
/// mapping on pre-append `NotLeader` vs post-append `OutcomeUnknown`.
struct ScriptedProposeLog {
    err: RaftError,
}

impl ReplicatedLog for ScriptedProposeLog {
    fn propose(&self, _payload: Vec<u8>) -> Result<CommitReceipt, RaftError> {
        Err(self.err.clone())
    }

    fn propose_batch(&self, _payloads: Vec<Vec<u8>>) -> Result<Vec<CommitReceipt>, RaftError> {
        Err(self.err.clone())
    }

    fn read_index(&self) -> Result<u64, RaftError> {
        Ok(0)
    }

    fn replay_from(&self, _from_index: u64) -> Result<Vec<CommittedEntry>, RaftError> {
        Ok(Vec::new())
    }

    fn leader_term(&self) -> LeaderTerm {
        LeaderTerm(7)
    }

    fn last_index(&self) -> u64 {
        0
    }

    fn compact_up_to(&self, _up_to_index: u64) -> Result<(), RaftError> {
        Ok(())
    }

    fn add_learner(&self, _node_id: NodeId, _addr: SocketAddr) -> Result<u64, RaftError> {
        Err(self.err.clone())
    }

    fn promote_learner(&self, _node_id: NodeId) -> Result<u64, RaftError> {
        Err(self.err.clone())
    }

    fn remove_voter(&self, _node_id: NodeId) -> Result<u64, RaftError> {
        Err(self.err.clone())
    }

    fn is_leader(&self) -> bool {
        true
    }

    fn leader_id(&self) -> Option<NodeId> {
        Some(2)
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

#[test]
fn raft_propose_not_leader_redirects_and_outcome_unknown_is_timeout() {
    let mut peers = HashMap::new();
    peers.insert(2, "127.0.0.1:42002".to_string());

    // Pre-append NotLeader from propose() returns DataError::NotLeader with leader hint.
    let not_leader_log = RaftDataLog::new(Arc::new(ScriptedProposeLog {
        err: RaftError::NotLeader {
            leader_hint: Some(2),
            current_term: LeaderTerm(7),
        },
    }))
    .with_peer_addrs(peers.clone());
    let err = not_leader_log.append(b"cmd").unwrap_err();
    assert!(
        matches!(err, DataError::NotLeader { ref leader_addr, .. } if leader_addr == "127.0.0.1:42002"),
        "expected NotLeader redirect from pre-append NotLeader, got {err:?}"
    );
    let err = not_leader_log.append_batch(&[b"cmd".to_vec()]).unwrap_err();
    assert!(
        matches!(err, DataError::NotLeader { ref leader_addr, .. } if leader_addr == "127.0.0.1:42002"),
        "expected NotLeader redirect from pre-append batch NotLeader, got {err:?}"
    );

    // Post-append OutcomeUnknown from propose() MUST stay an ambiguous DataError::Timeout.
    let unknown_log = RaftDataLog::new(Arc::new(ScriptedProposeLog {
        err: RaftError::OutcomeUnknown {
            leader_hint: Some(2),
            current_term: LeaderTerm(8),
        },
    }))
    .with_peer_addrs(peers);
    let err = unknown_log.append(b"cmd").unwrap_err();
    assert!(
        matches!(err, DataError::Timeout(_)),
        "expected Timeout for OutcomeUnknown, got {err:?}"
    );
    let err = unknown_log.append_batch(&[b"cmd".to_vec()]).unwrap_err();
    assert!(
        matches!(err, DataError::Timeout(_)),
        "expected Timeout for batch OutcomeUnknown, got {err:?}"
    );

    // End-to-end 3-node cluster: a write sent to a follower returns NotLeader with the leader's
    // client address (not Timeout) and DataClient redirects cleanly to commit on the leader.
    let cluster = RaftDataCluster::start_3node("propose-redirect", WalDurability::InMemory, 1_000);
    let leader_id = cluster
        .wait_for_leader(Duration::from_secs(30), None)
        .expect("leader elected");
    let follower_id = [1, 2, 3]
        .into_iter()
        .find(|&id| id != leader_id)
        .expect("follower id");

    let leader_addr = cluster.replicas[&leader_id].client_addr.clone();
    let mut leader_cli = cluster.replicas[&leader_id].client();
    let dict = leader_cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ns", "redir"))
        .expect("create dict on leader");
    cluster.wait_all_applied(
        cluster.replicas[&leader_id].raft.applied_index(),
        Duration::from_secs(10),
    );

    let mut follower_cli = cluster.replicas[&follower_id].client();
    let redirect_addr = match follower_cli
        .dict_put(dict.object_id, &[(b"k".as_slice(), b"v".as_slice())], true)
        .unwrap_err()
    {
        DataError::NotLeader { leader_addr, .. } => leader_addr,
        other => panic!("expected DataError::NotLeader from follower write, got {other:?}"),
    };
    assert_eq!(redirect_addr, leader_addr);

    let mut redirected = DataClient::connect_str(&redirect_addr).expect("connect redirected");
    redirected
        .dict_put(dict.object_id, &[(b"k".as_slice(), b"v".as_slice())], true)
        .expect("write succeeds after following NotLeader hint");
    let vals = redirected
        .dict_get(dict.object_id, &[b"k"], false)
        .expect("linearizable read after redirected write");
    assert_eq!(
        vals[0].as_ref().map(|i| i.value.as_slice()),
        Some(b"v".as_slice())
    );
}

#[test]
fn raft_3node_sound_leader_lease_reads_and_failover() {
    let cluster = RaftDataCluster::start_3node_configured(
        "sound-lease",
        WalDurability::InMemory,
        2_000,
        |rcfg| {
            rcfg.heartbeat_interval_ms = 25;
            rcfg.election_timeout_min_ms = 200;
            rcfg.election_timeout_max_ms = 400;
            rcfg.check_quorum = true;
            // Keep check_quorum longer than the lease window so we verify lease expiry blocks
            // stale linearizable reads on a partitioned leader even before check_quorum fires.
            rcfg.check_quorum_timeout_ms = 5_000;
            rcfg.lease_reads = true;
            rcfg.lease_margin_ms = 30;
            rcfg.default_timeout = Duration::from_millis(500);
        },
    );

    let leader1 = cluster
        .wait_for_leader(Duration::from_secs(15), None)
        .expect("initial leader elected");

    // Wait for leader1 to hold an active sound leader lease.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cluster.replicas[&leader1].raft_log.has_lease() {
        assert!(Instant::now() < deadline, "leader1 never acquired lease");
        thread::sleep(Duration::from_millis(5));
    }

    let mut cli1 = cluster.replicas[&leader1].client();
    let dict = cli1
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ns", "lease"))
        .expect("create dict");
    cli1.dict_put(
        dict.object_id,
        &[(b"k1".as_slice(), b"v1".as_slice())],
        true,
    )
    .expect("put k1=v1 on leader1");

    // Linearizable read served via leader1's sound lease.
    assert!(cluster.replicas[&leader1].raft_log.has_lease());
    let vals = cli1
        .dict_get(dict.object_id, &[b"k1"], false)
        .expect("linearizable lease read on leader1");
    assert_eq!(
        vals[0].as_ref().map(|i| i.value.as_slice()),
        Some(b"v1".as_slice())
    );

    // Partition leader1 so the remaining two nodes elect a new leader.
    cluster.replicas[&leader1].raft.set_partitioned(true);
    let leader2 = cluster
        .wait_for_leader(Duration::from_secs(15), Some(leader1))
        .expect("new leader elected after leader1 partition");
    assert_ne!(leader2, leader1);

    // Wait for leader2 to acquire its own sound lease and serve linearizable writes + reads.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cluster.replicas[&leader2].raft_log.has_lease() {
        assert!(Instant::now() < deadline, "leader2 never acquired lease");
        thread::sleep(Duration::from_millis(5));
    }

    let mut cli2 = cluster.replicas[&leader2].client();
    cli2.dict_put(
        dict.object_id,
        &[
            (b"k1".as_slice(), b"v2".as_slice()),
            (b"k2".as_slice(), b"after-failover".as_slice()),
        ],
        true,
    )
    .expect("write on leader2");
    assert!(cluster.replicas[&leader2].raft_log.has_lease());
    let vals2 = cli2
        .dict_get(dict.object_id, &[b"k1", b"k2"], false)
        .expect("linearizable lease read on leader2");
    assert_eq!(
        vals2
            .iter()
            .map(|o| o.as_ref().map(|i| i.value.as_slice()))
            .collect::<Vec<_>>(),
        vec![Some(b"v2".as_slice()), Some(b"after-failover".as_slice())]
    );

    // Deposed leader1's lease MUST have expired before leader2 could be elected; a linearizable
    // read against deposed leader1 MUST NOT return stale "v1".
    assert!(
        !cluster.replicas[&leader1].raft_log.has_lease(),
        "deposed leader1 must not hold a lease after leader2 was elected"
    );
    let stale_check = cli1
        .dict_get(dict.object_id, &[b"k1"], true)
        .expect("stale read on partitioned leader1");
    assert_eq!(
        stale_check[0].as_ref().map(|i| i.value.as_slice()),
        Some(b"v1".as_slice()),
        "partitioned leader1 still holds stale v1 locally"
    );
    let lin_err = cli1
        .dict_get(dict.object_id, &[b"k1"], false)
        .expect_err("deposed leader1 must reject linearizable read after lease expiry");
    assert!(
        matches!(lin_err, DataError::Timeout(_) | DataError::NotLeader { .. }),
        "expected Timeout or NotLeader from deposed leader1, got {lin_err:?}"
    );

    // Heal leader1; it steps down to follower and redirects linearizable reads to leader2.
    cluster.replicas[&leader1].raft.set_partitioned(false);
    let leader2_addr = cluster.replicas[&leader2].client_addr.clone();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match cli1.dict_get(dict.object_id, &[b"k1"], false) {
            Err(DataError::NotLeader { leader_addr, .. }) if leader_addr == leader2_addr => break,
            other => {
                assert!(
                    Instant::now() < deadline,
                    "healed leader1 never redirected to leader2 ({leader2_addr}): last={other:?}"
                );
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}
