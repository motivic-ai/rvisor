//! A real three-voter log. Delay delivery of its parked receipt to the data service
//! across the lease barrier, then release it when the actor answers the second read.
use super::*;
use rvisor_infra_data::{DataLogEntry, UnresolvedSync};
use std::sync::{Mutex, mpsc};

struct DelayedReceipt {
    log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    hold: AtomicBool,
    hold_success: Mutex<Option<(mpsc::Sender<u64>, mpsc::Receiver<()>)>>,
}

impl DataLog for DelayedReceipt {
    fn proposal_timeout(&self) -> Duration {
        self.log.proposal_timeout()
    }
    fn append(&self, p: &[u8]) -> Result<u64, DataError> {
        self.log.append(p)
    }
    fn append_batch(&self, p: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        self.log.append_batch(p)
    }
    fn append_enqueue_for_term(
        &self,
        p: &[u8],
        term: Option<LeaderTerm>,
        generation: Option<u64>,
    ) -> Result<(u64, u64), DataError> {
        self.log.append_enqueue_for_term(p, term, generation)
    }
    fn wait_synced_index(&self, tok: u64) -> Result<u64, DataError> {
        let index = self.log.wait_synced_index(tok)?;
        let hold = self.hold_success.lock().unwrap().take();
        if let Some((committed, release)) = hold {
            committed.send(index).unwrap();
            let _ = release.recv_timeout(Duration::from_secs(12));
        }
        Ok(index)
    }
    fn is_unresolved(&self, tok: u64) -> bool {
        self.log.is_unresolved(tok)
    }
    fn poll_unresolved(&self, tok: u64) -> UnresolvedSync {
        if self.hold.load(Ordering::Acquire) {
            UnresolvedSync::Pending
        } else {
            self.log.poll_unresolved(tok)
        }
    }
    fn forget_unresolved(&self, tok: u64) {
        self.log.forget_unresolved(tok);
    }
    fn linearize_barrier(&self) -> Result<u64, DataError> {
        self.log.linearize_barrier()
    }
    fn actor_read_index(&self) -> Result<u64, DataError> {
        let index = self.log.actor_read_index()?;
        self.hold.store(false, Ordering::Release);
        Ok(index)
    }
    fn replay_from(&self, i: u64) -> Result<Vec<DataLogEntry>, DataError> {
        self.log.replay_from(i)
    }
    fn leader_term(&self) -> LeaderTerm {
        self.log.leader_term()
    }
    fn advance_leader_term(&self, t: LeaderTerm) -> Result<LeaderTerm, DataError> {
        self.log.advance_leader_term(t)
    }
    fn last_index(&self) -> u64 {
        self.log.last_index()
    }
    fn compact_up_to(&self, i: u64) -> Result<(), DataError> {
        self.log.compact_up_to(i)
    }
    fn flush(&self) -> Result<(), DataError> {
        self.log.flush()
    }
    fn is_replicated(&self) -> bool {
        true
    }
    fn is_leader(&self) -> bool {
        self.log.is_leader()
    }
}

#[test]
fn parked_write_read_sees_a_put_already_applied_on_a_follower() {
    let cl = RaftDataCluster::start_3node_configured(
        "parked-read",
        WalDurability::InMemory,
        1000,
        |cfg| {
            cfg.default_timeout = Duration::from_millis(300);
            cfg.lease_reads = true;
        },
    );
    let leader = cl.wait_for_leader(Duration::from_secs(10), None).unwrap();
    let followers: Vec<_> = [1, 2, 3].into_iter().filter(|&id| id != leader).collect();
    let adapter = Arc::new(DelayedReceipt {
        log: cl.replicas[&leader].raft_log.clone(),
        hold: AtomicBool::new(true),
        hold_success: Mutex::default(),
    });
    let service = DataService::open(
        DataServiceConfig::default(),
        adapter.clone(),
        Arc::new(MemoryStore::new()),
        cl.clock.clone(),
    )
    .unwrap();
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::new(service))
        .unwrap()
        .with_reaper(false)
        .spawn();
    let mut client = DataClient::connect(server.bound_addr()).unwrap();
    bound_client_waits(&client);
    let q = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "read", "queue"))
        .unwrap()
        .object_id;
    client.queue_put_batch(q, &["seed"], true).unwrap();
    let before = adapter.last_index();
    set_partitioned(&cl, &followers, true);
    assert!(matches!(
        client.queue_put_batch(q, &["late"], true),
        Err(DataError::Timeout(_))
    ));
    reconnect_and_wait(&cl, &followers, before, 1);
    let mut observer = cl.replicas[&followers[0]].client();
    bound_client_waits(&observer);
    let visible = observer.queue_peek(q, None, 10, 64, true).unwrap().entries;
    assert_eq!(visible.len(), 2);
    assert!(adapter.hold.load(Ordering::Acquire));
    // With a live lease the first barrier succeeds in isolation. The parked head
    // needs a fresh quorum response before the fixture may release its receipt.
    set_partitioned(&cl, &followers, true);
    assert!(adapter.log.has_lease());
    assert!(matches!(
        client.queue_peek(q, None, 10, 64, false),
        Err(DataError::Timeout(_))
    ));
    assert!(adapter.hold.load(Ordering::Acquire));
    set_partitioned(&cl, &followers, false);
    let seen = client.queue_peek(q, None, 10, 64, false).unwrap().entries;
    let messages = |entries: Vec<rvisor_infra_data::QueuePeekEntry>| {
        entries
            .into_iter()
            .map(|e| (e.seq, e.preview))
            .collect::<Vec<_>>()
    };
    assert_eq!(messages(seen), messages(visible));
}

#[test]
fn durable_get_at_its_deadline_waits_for_a_committed_put() {
    let cl = RaftDataCluster::start_3node("held-put-receipt", WalDurability::InMemory, 1000);
    let leader = cl.wait_for_leader(Duration::from_secs(8), None).unwrap();
    let follower = cl.replicas.values().find(|r| r.node_id != leader).unwrap();
    let log = Arc::new(DelayedReceipt {
        log: cl.replicas[&leader].raft_log.clone(),
        hold: AtomicBool::new(false),
        hold_success: Mutex::default(),
    });
    let service = DataService::open(
        DataServiceConfig {
            time_durable_writes: true,
            ..Default::default()
        },
        log.clone(),
        Arc::new(MemoryStore::new()),
        cl.clock.clone(),
    )
    .unwrap();
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::new(service))
        .unwrap()
        .spawn();
    let mut writer = DataClient::connect(server.bound_addr()).unwrap();
    let mut reader = DataClient::connect(server.bound_addr()).unwrap();
    let mut observer = follower.client();
    for client in [&writer, &reader, &observer] {
        bound_client_waits(client);
    }
    let q = writer
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "read", "queue"))
        .unwrap()
        .object_id;
    let before = log.last_index();
    let (committed, receipt) = mpsc::channel();
    let (release, held) = mpsc::channel();
    *log.hold_success.lock().unwrap() = Some((committed, held));
    thread::scope(|scope| {
        let put = scope.spawn(move || writer.queue_put_batch(q, &["only"], true));
        let index = receipt.recv_timeout(Duration::from_secs(8)).unwrap();
        assert_eq!(index, before + 1);
        cl.wait_all_applied(index, Duration::from_secs(5));
        let visible = observer.queue_peek(q, None, 1, 64, true).unwrap().entries;
        assert_eq!(visible.len(), 1);
        assert_eq!(
            (visible[0].seq, visible[0].preview.as_slice()),
            (0, b"only".as_slice())
        );

        let service = server.service();
        let gates = service.durable_timing().gate_waits;
        let get = scope.spawn(move || {
            reader.queue_get_with_durability(q, "reader", 1, 20, 60_000, true, true)
        });
        // The get sets its deadline before acquiring the gate for its first selection.
        let until = Instant::now() + Duration::from_secs(5);
        while service.durable_timing().gate_waits == gates {
            assert!(Instant::now() < until, "get did not reach its gate");
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(50));
        release.send(()).unwrap();
        let reply = put.join().unwrap().unwrap();
        assert_eq!((reply.first_seq, reply.last_seq, reply.backlog), (0, 0, 1));
        let items = get.join().unwrap().unwrap();
        assert_eq!(items.len(), 1, "put at {index}, tail {}", log.last_index());
        assert_eq!(
            (items[0].seq, items[0].payload.as_slice()),
            (0, b"only".as_slice())
        );
        assert_eq!(log.last_index(), index + 1);
    });
}

#[test]
fn parked_write_put_and_piggyback_expiry_share_an_index() {
    let (mut cl, leader, followers) = cluster_with_short_write_wait("atomic-queue-write");
    // Only the writer may flush the pending expiry on this leader.
    cl.replicas
        .get_mut(&leader)
        .unwrap()
        .server
        .take()
        .unwrap()
        .shutdown();
    let (_server, mut writer) = service_without_snapshots_or_reaper(&cl, leader);
    bound_client_waits(&writer);
    let q = writer
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "atomic",
            "queue",
        ))
        .unwrap()
        .object_id;
    writer
        .queue_put_batch_with_max_wait(q, &["expire"], 10, true)
        .unwrap();
    cl.clock.advance_ms(20);
    assert_eq!(writer.queue_stats(q).unwrap().total_expired, 1);
    let before = cl.replicas[&leader].raft.last_index();
    writer.queue_put_batch(q, &["keep"], true).unwrap();
    assert_eq!(cl.replicas[&leader].raft.last_index(), before + 1);
    cl.wait_all_applied(before + 1, Duration::from_secs(8));
    let state = cl.replicas[&followers[0]]
        .raft
        .query_state(move |sm| sm_queue_stats(sm, q))
        .unwrap();
    assert_eq!((state.queued, state.total_expired), (1, 1));
    // A one-call removal and an ack of a claimed delivery use the same record rule.
    for auto_ack in [true, false] {
        if !auto_ack {
            writer.queue_put_batch(q, &["next"], true).unwrap();
        }
        let delivery = if auto_ack {
            None
        } else {
            Some(writer.queue_get(q, "worker", 1, 0, 60_000, false).unwrap()[0].delivery_id)
        };
        writer
            .queue_put_batch_with_max_wait(q, &["expire too"], 10, true)
            .unwrap();
        cl.clock.advance_ms(20);
        let expired = if auto_ack { 2 } else { 3 };
        assert_eq!(writer.queue_stats(q).unwrap().total_expired, expired);
        let before = cl.replicas[&leader].raft.last_index();
        if let Some(did) = delivery {
            assert_eq!(writer.queue_ack(q, &[did], true).unwrap(), 1);
        } else {
            assert_eq!(
                writer
                    .queue_get(q, "worker", 1, 0, 60_000, true)
                    .unwrap()
                    .len(),
                1
            );
        }
        assert_eq!(cl.replicas[&leader].raft.last_index(), before + 1);
        cl.wait_all_applied(before + 1, Duration::from_secs(8));
        let state = cl.replicas[&followers[0]]
            .raft
            .query_state(move |sm| sm_queue_stats(sm, q))
            .unwrap();
        assert_eq!(
            (state.queued, state.total_expired, state.total_acked),
            (0, expired, expired - 1)
        );
    }
}

#[test]
fn parked_write_gate_deadline_preserves_the_predecessor() {
    let (cl, leader, followers) = cluster_with_short_write_wait("gate-deadline");
    let mut client = cl.replicas[&leader].client();
    bound_client_waits(&client);
    let q = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "deadline",
            "counter",
        ))
        .unwrap()
        .object_id;
    client.counter_add(q, 1, true).unwrap();
    let before = cl.replicas[&leader].raft.last_index();
    set_partitioned(&cl, &followers, true);
    assert!(matches!(
        client.counter_add(q, 1, true),
        Err(DataError::Timeout(_))
    ));
    let start = Instant::now();
    assert!(matches!(
        client.counter_cas(q, 2, 50, true),
        Err(DataError::Timeout(_))
    ));
    assert!(start.elapsed() < Duration::from_secs(2));
    reconnect_and_wait(&cl, &followers, before, 1);
    assert_eq!(client.counter_add(q, 1, true).unwrap(), 3);
}

#[test]
fn a_get_at_its_deadline_does_not_wait_for_a_later_put() {
    let cl = RaftDataCluster::start_3node_configured(
        "later-put",
        WalDurability::InMemory,
        1000,
        |cfg| cfg.default_timeout = Duration::from_millis(120),
    );
    let leader = cl.wait_for_leader(Duration::from_secs(8), None).unwrap();
    let log = Arc::new(DelayedReceipt {
        log: cl.replicas[&leader].raft_log.clone(),
        hold: AtomicBool::new(false),
        hold_success: Mutex::default(),
    });
    let service = DataService::open(
        Default::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        cl.clock.clone(),
    )
    .unwrap();
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::new(service))
        .unwrap()
        .with_reaper(false)
        .spawn();
    let svc = server.service();
    let mut first = DataClient::connect(server.bound_addr()).unwrap();
    let mut second = DataClient::connect(server.bound_addr()).unwrap();
    bound_client_waits(&first);
    bound_client_waits(&second);
    let q = first
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "read", "queue"))
        .unwrap()
        .object_id;
    let hold = || {
        let (committed, receipt) = mpsc::channel();
        let (release, held) = mpsc::channel();
        *log.hold_success.lock().unwrap() = Some((committed, held));
        (receipt, release)
    };
    thread::scope(|scope| {
        let (receipt, release) = hold();
        let put = scope.spawn(move || first.queue_put_batch_with_max_wait(q, &["short"], 10, true));
        receipt.recv_timeout(Duration::from_secs(5)).unwrap();
        let (reply, received) = mpsc::channel();
        scope.spawn(move || {
            let mut request = BinWriter::new();
            request.write_u64(q);
            request.write_str("reader");
            request.write_u32(1);
            request.write_u32(600);
            request.write_u64(60_000);
            request.write_u8(1);
            let mut out = BinWriter::new();
            let answer = svc
                .dispatch_frame(
                    Opcode::QueueGet,
                    rvisor_infra_data::FLAG_DURABLE,
                    95,
                    request.into_vec(),
                    &mut out,
                )
                .0;
            reply.send((answer, out.into_vec())).unwrap();
        });
        let until = Instant::now() + Duration::from_secs(5);
        while !svc.queue_has_waiters(q) {
            assert!(
                Instant::now() < until,
                "get did not sleep after its empty selection"
            );
            thread::sleep(Duration::from_millis(1));
        }
        cl.clock.advance_ms(50);
        release.send(()).unwrap();
        assert_eq!(put.join().unwrap().unwrap().backlog, 0);
        let (receipt, release) = hold();
        let put = scope.spawn(move || second.queue_put_batch(q, &["later"], true));
        receipt.recv_timeout(Duration::from_secs(5)).unwrap();
        let at_deadline = received.recv_timeout(Duration::from_millis(1100));
        let cancelled = svc.cancel_stream(95);
        release.send(()).unwrap();
        put.join().unwrap().unwrap();
        let finished = at_deadline.is_ok();
        let (answer, body) =
            at_deadline.unwrap_or_else(|_| received.recv_timeout(Duration::from_secs(5)).unwrap());
        assert!(
            finished && !cancelled && answer.is_ok() && body == 0u32.to_le_bytes(),
            "finished={finished}, cancelled={cancelled}, answer={answer:?}, body={body:?}"
        );
    });
}
