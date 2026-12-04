use super::*;

#[test]
fn a_raise_waits_for_an_old_writers_wal_handoff() {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_DURABLE, FLAG_GRANT, Opcode};
    let log = Arc::new(PauseOnWalCmdLog::new());
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(100)),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "c"))
        .unwrap()
        .object_id;
    let (_, signed) = placement_grants(
        &[&svc],
        vec![rvisor_protocol::DataGrantEntry::new(
            oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_WRITE,
        )],
    );
    let low = svc.verify_grant(&signed(1), HOLDER).unwrap();
    let high = signed(2);
    const COUNTER_ADD: u8 = 12;
    log.arm(COUNTER_ADD);
    thread::scope(|scope| {
        let svc = &svc;
        let write = scope.spawn(move || {
            let mut body = BinWriter::new();
            body.write_u64(oid);
            body.write_i64(7);
            svc.dispatch_frame_for_caller(
                1,
                Caller::Job(&low),
                Opcode::CounterAdd,
                FLAG_GRANT | FLAG_DURABLE,
                1,
                body.into_vec(),
                &mut BinWriter::new(),
            )
            .0
            .unwrap();
        });
        log.wait_until_paused(Duration::from_secs(5));
        let (start, started) = std::sync::mpsc::channel();
        let (done, reply) = std::sync::mpsc::channel();
        scope.spawn(move || {
            start.send(()).unwrap();
            done.send(svc.verify_grant(&high, HOLDER)).unwrap();
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let early = reply.recv_timeout(Duration::from_millis(250));
        log.release();
        write.join().unwrap();
        assert!(matches!(
            early,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        reply.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    });
    let records = log.replay_from(1).unwrap();
    let tail = &records[records.len() - 2..];
    assert_eq!([tail[0].payload[0], tail[1].payload[0]], [COUNTER_ADD, 28]);
}

#[test]
fn review_raise_waits_for_serial_counter_set() {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_DURABLE, FLAG_GRANT, Opcode};
    let log = Arc::new(PauseOnWalCmdLog::new());
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(100)),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "c"))
        .unwrap()
        .object_id;
    let (_, signed) = placement_grants(
        &[&svc],
        vec![rvisor_protocol::DataGrantEntry::new(
            oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_WRITE,
        )],
    );
    let low = svc.verify_grant(&signed(1), HOLDER).unwrap();
    let high = signed(2);
    const COUNTER_SET: u8 = 11;
    log.arm(COUNTER_SET);
    thread::scope(|scope| {
        let svc = &svc;
        let write = scope.spawn(move || {
            let mut body = BinWriter::new();
            body.write_u64(oid);
            body.write_i64(7);
            svc.dispatch_frame_for_caller(
                1,
                Caller::Job(&low),
                Opcode::CounterSet,
                FLAG_GRANT | FLAG_DURABLE,
                1,
                body.into_vec(),
                &mut BinWriter::new(),
            )
            .0
            .unwrap();
        });
        log.wait_until_paused(Duration::from_secs(5));
        let (start, started) = std::sync::mpsc::channel();
        let (done, reply) = std::sync::mpsc::channel();
        scope.spawn(move || {
            start.send(()).unwrap();
            done.send(svc.verify_grant(&high, HOLDER)).unwrap();
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let early = reply.recv_timeout(Duration::from_millis(250));
        log.release();
        write.join().unwrap();
        assert!(matches!(
            early,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        reply.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    });
    let records = log.replay_from(1).unwrap();
    let tail = &records[records.len() - 2..];
    assert_eq!([tail[0].payload[0], tail[1].payload[0]], [COUNTER_SET, 28]);
}

#[test]
fn review_ambiguous_raise_same_term() {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_DURABLE, FLAG_GRANT, Opcode};
    use rvisor_protocol::LeaderTerm;
    const WAL_FENCE_RAISE: u8 = 28;
    struct ShortDeadline {
        raft: Arc<RaftNode<DataRaftStateMachine>>,
        log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
        arm: AtomicBool,
    }
    impl DataLog for ShortDeadline {
        fn append(&self, bytes: &[u8]) -> Result<u64, DataError> {
            if bytes.first() == Some(&WAL_FENCE_RAISE) && self.arm.swap(false, Ordering::SeqCst) {
                self.raft.set_partitioned(true);
                let r =
                    self.raft
                        .propose_with_timeout(bytes.to_vec(), None, Duration::from_millis(25));
                self.raft.set_partitioned(false);
                assert!(
                    matches!(r, Err(rvisor_infra_log::raft::RaftError::Timeout)),
                    "{r:?}"
                );
                return Err(DataError::Timeout("proposal receipt timed out".into()));
            }
            self.log.append(bytes)
        }
        fn append_enqueue_for_term(
            &self,
            payload: &[u8],
            expected_term: Option<LeaderTerm>,
            unless_refused_since: Option<u64>,
        ) -> Result<(u64, u64), DataError> {
            self.log
                .append_enqueue_for_term(payload, expected_term, unless_refused_since)
        }
        fn append_enqueue_prefixed_for_term(
            &self,
            prefix: &[u8],
            payload: &[u8],
            expected_term: Option<LeaderTerm>,
            unless_refused_since: Option<u64>,
        ) -> Result<(u64, u64), DataError> {
            self.log.append_enqueue_prefixed_for_term(
                prefix,
                payload,
                expected_term,
                unless_refused_since,
            )
        }
        fn wait_synced(&self, sync_token: u64) -> Result<(), DataError> {
            self.log.wait_synced(sync_token)
        }
        fn wait_synced_index(&self, sync_token: u64) -> Result<u64, DataError> {
            self.log.wait_synced_index(sync_token)
        }
        fn append_batch(&self, bytes: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
            self.log.append_batch(bytes)
        }
        fn replay_from(
            &self,
            from: u64,
        ) -> Result<Vec<rvisor_infra_data::DataLogEntry>, DataError> {
            self.log.replay_from(from)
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
        fn compact_up_to(&self, idx: u64) -> Result<(), DataError> {
            self.log.compact_up_to(idx)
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
        fn check_leader(&self) -> Result<(), DataError> {
            self.log.check_leader()
        }
        fn linearize_barrier(&self) -> Result<u64, DataError> {
            self.log.linearize_barrier()
        }
        fn actor_read_index(&self) -> Result<u64, DataError> {
            self.log.actor_read_index()
        }
        fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, DataError> {
            self.log.state_snapshot()
        }
        fn has_state_snapshot(&self) -> bool {
            self.log.has_state_snapshot()
        }
    }

    let c = RaftCluster::start_3node("review-lost-raise", 2_000_000);
    let id = c.wait_for_leader(Duration::from_secs(10));
    let member = &c.replicas[&id];
    let log = Arc::new(ShortDeadline {
        raft: member.raft.clone(),
        log: member.raft_log.clone(),
        arm: AtomicBool::new(false),
    });
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        c.clock.clone(),
    )
    .unwrap();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "counter"))
        .unwrap()
        .object_id;
    let (job, signed) = placement_grants(
        &[&svc],
        vec![rvisor_protocol::DataGrantEntry::new(
            oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_WRITE,
        )],
    );
    let old = svc.verify_grant(&signed(1), HOLDER).unwrap();
    let term = log.leader_term();
    log.arm.store(true, Ordering::SeqCst);
    assert!(matches!(
        svc.verify_grant(&signed(2), HOLDER),
        Err(DataError::Timeout(_))
    ));
    wait_until(
        Duration::from_secs(5),
        "actor applied timed-out fence",
        || {
            member
                .raft
                .query_state(move |sm| sm.service().highest_fence(job))
                .unwrap()
                .is_some_and(|f| f.epoch == 2)
        },
    );
    let raised = log.replay_from(1).unwrap().last().unwrap().index;
    let admitted = svc.verify_grant(&signed(1), HOLDER);
    let mut body = BinWriter::new();
    body.write_u64(oid);
    body.write_i64(7);
    let mut out = BinWriter::new();
    let result = svc
        .dispatch_frame_for_caller(
            1,
            Caller::Job(&old),
            Opcode::CounterAdd,
            FLAG_GRANT | FLAG_DURABLE,
            1,
            body.into_vec(),
            &mut out,
        )
        .0;
    let records: Vec<_> = log
        .replay_from(raised)
        .unwrap()
        .iter()
        .map(|r| (r.index, r.term, r.payload.first().copied()))
        .collect();
    assert_eq!(log.leader_term(), term);
    assert_eq!(svc.highest_fence(job).unwrap().epoch, 2);
    assert_eq!(
        member
            .raft
            .query_state(move |sm| sm.service().highest_fence(job))
            .unwrap()
            .unwrap()
            .epoch,
        2
    );
    assert!(matches!(admitted, Err(DataError::FencingTokenStale(_))));
    assert!(matches!(result, Err(DataError::FencingTokenStale(_))));
    assert_eq!(records, vec![(raised, term, Some(WAL_FENCE_RAISE))]);
}

#[test]
fn unconfirmed_raise_that_did_not_commit_writes_record_on_retry() {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_DURABLE, FLAG_GRANT, Opcode};
    use rvisor_protocol::LeaderTerm;
    const WAL_SESSION_OPEN_FENCED: u8 = 24;
    const WAL_FENCE_RAISE: u8 = 28;
    struct DropOnceOnTagLog {
        inner: Arc<LocalWalDataLog>,
        drop_tag: std::sync::atomic::AtomicU8,
    }
    impl DropOnceOnTagLog {
        fn new() -> Self {
            Self {
                inner: Arc::new(LocalWalDataLog::in_memory()),
                drop_tag: std::sync::atomic::AtomicU8::new(0),
            }
        }
        fn arm(&self, tag: u8) {
            self.drop_tag.store(tag, Ordering::SeqCst);
        }
    }
    impl DataLog for DropOnceOnTagLog {
        fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
            let tag = payload.first().copied().unwrap_or(0);
            if tag != 0
                && self
                    .drop_tag
                    .compare_exchange(tag, 0, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                return Err(DataError::Timeout(
                    "ambiguous timeout without commit".into(),
                ));
            }
            self.inner.append(payload)
        }
        fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
            self.inner.append_batch(payloads)
        }
        fn replay_from(
            &self,
            from_index: u64,
        ) -> Result<Vec<rvisor_infra_data::DataLogEntry>, DataError> {
            self.inner.replay_from(from_index)
        }
        fn leader_term(&self) -> LeaderTerm {
            self.inner.leader_term()
        }
        fn advance_leader_term(&self, term: LeaderTerm) -> Result<LeaderTerm, DataError> {
            self.inner.advance_leader_term(term)
        }
        fn last_index(&self) -> u64 {
            self.inner.last_index()
        }
        fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
            self.inner.compact_up_to(up_to_index)
        }
        fn flush(&self) -> Result<(), DataError> {
            self.inner.flush()
        }
    }

    let log = Arc::new(DropOnceOnTagLog::new());
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(100)),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "c"))
        .unwrap()
        .object_id;
    let (job, signed) = placement_grants(
        &[&svc],
        vec![rvisor_protocol::DataGrantEntry::new(
            oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_WRITE,
        )],
    );
    let old = svc.verify_grant(&signed(1), HOLDER).unwrap();
    let before = log.last_index();

    // First epoch-2 presentation times out WITHOUT committing to the log.
    log.arm(WAL_FENCE_RAISE);
    assert!(matches!(
        svc.verify_grant(&signed(2), HOLDER),
        Err(DataError::Timeout(_))
    ));
    assert_eq!(log.last_index(), before);
    assert_eq!(svc.highest_fence(job).unwrap().epoch, 2);

    // Lower pair is immediately refused on both presentation and held handle.
    assert!(matches!(
        svc.verify_grant(&signed(1), HOLDER),
        Err(DataError::FencingTokenStale(_))
    ));
    let mut body = BinWriter::new();
    body.write_u64(oid);
    body.write_i64(7);
    assert!(matches!(
        svc.dispatch_frame_for_caller(
            1,
            Caller::Job(&old),
            Opcode::CounterAdd,
            FLAG_GRANT | FLAG_DURABLE,
            1,
            body.into_vec(),
            &mut BinWriter::new(),
        )
        .0,
        Err(DataError::FencingTokenStale(_))
    ));
    assert_eq!(log.last_index(), before);

    // Retrying epoch 2 MUST NOT take the equal-fence shortcut; it must commit the raise record.
    svc.verify_grant(&signed(2), HOLDER).unwrap();
    assert_eq!(log.last_index(), before + 1);
    let committed = log.replay_from(before + 1).unwrap();
    assert_eq!(committed.len(), 1);
    assert_eq!(committed[0].payload[0], WAL_FENCE_RAISE);

    // Now that epoch 2 is confirmed committed, presenting it again takes the equal-fence shortcut.
    svc.verify_grant(&signed(2), HOLDER).unwrap();
    assert_eq!(log.last_index(), before + 1);

    // Second site: SessionOpenFenced timing out without committing also marks the fence unconfirmed.
    let job2 = JobId::new(9, 44);
    let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(1).unwrap());
    let svc2 = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(100)),
    )
    .unwrap();
    svc2.start_serving().unwrap();
    assert!(svc2.require_grants(DataGrantVerifier::new([issuer.active_public_key()]), "aud",));
    let signed2 = |epoch: u64| {
        issuer
            .issue(&rvisor_protocol::DataGrant {
                kid: 1,
                job_id: job2,
                incarnation: 1,
                attempt: rvisor_protocol::Attempt(1),
                epoch: rvisor_protocol::PlacementEpoch(epoch),
                worker_id: 1,
                not_after_unix_ms: u64::MAX / 2,
                ephemeral_kinds: 0,
                audience: "aud".into(),
                namespace: "ns".into(),
                holder: "spiffe://rvisor.test/region/r/worker/w-1".into(),
                entries: Vec::new(),
            })
            .unwrap()
    };
    svc2.verify_grant(&signed2(1), HOLDER).unwrap();
    let before2 = log.last_index();
    let mut fenced_req = BinWriter::new();
    fenced_req.write_u64(60_000);
    fenced_req.write_u32(u32::from(job2.shard));
    fenced_req.write_u64(job2.sequence);
    fenced_req.write_u64(1);
    fenced_req.write_u64(2);
    log.arm(WAL_SESSION_OPEN_FENCED);
    assert!(matches!(
        svc2.dispatch_frame_for_caller(
            2,
            Caller::None,
            Opcode::SessionOpenFenced,
            FLAG_DURABLE,
            1,
            fenced_req.into_vec(),
            &mut BinWriter::new(),
        )
        .0,
        Err(DataError::Timeout(_))
    ));
    assert_eq!(log.last_index(), before2);
    assert!(matches!(
        svc2.verify_grant(&signed2(1), HOLDER),
        Err(DataError::FencingTokenStale(_))
    ));
    svc2.verify_grant(&signed2(2), HOLDER).unwrap();
    assert_eq!(log.last_index(), before2 + 1);
    let committed2 = log.replay_from(before2 + 1).unwrap();
    assert_eq!(committed2[0].payload[0], WAL_FENCE_RAISE);
}

#[test]
fn three_voter_aba_leadership_rejects_paused_old_write() {
    use rvisor_infra_data::{BinReader, BinWriter, Caller, FLAG_DURABLE, FLAG_GRANT, Opcode};
    use rvisor_protocol::LeaderTerm;
    use std::sync::{Condvar, Mutex};

    const COUNTER_ADD: u8 = 12;

    struct PauseBeforeEnqueueLog {
        log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
        state: Mutex<(Option<u8>, bool, bool)>, // (armed_tag, paused, released)
        cv: Condvar,
    }
    impl PauseBeforeEnqueueLog {
        fn new(log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>) -> Self {
            Self {
                log,
                state: Mutex::new((None, false, false)),
                cv: Condvar::new(),
            }
        }
        fn arm(&self, tag: u8) {
            let mut s = self.state.lock().unwrap();
            *s = (Some(tag), false, false);
        }
        fn wait_until_paused(&self, timeout: Duration) {
            let mut s = self.state.lock().unwrap();
            let (guard, res) = self.cv.wait_timeout_while(s, timeout, |st| !st.1).unwrap();
            s = guard;
            assert!(s.1 && !res.timed_out(), "writer did not reach log handoff");
        }
        fn release(&self) {
            let mut s = self.state.lock().unwrap();
            s.2 = true;
            self.cv.notify_all();
        }
        fn maybe_pause(&self, payload: &[u8]) {
            let mut s = self.state.lock().unwrap();
            if s.0.is_some_and(|tag| payload.first() == Some(&tag)) {
                s.0 = None;
                s.1 = true;
                self.cv.notify_all();
                let (guard, res) = self
                    .cv
                    .wait_timeout_while(s, Duration::from_secs(15), |st| !st.2)
                    .unwrap();
                assert!(
                    !res.timed_out(),
                    "paused writer timed out waiting for release"
                );
                drop(guard);
            }
        }
    }
    impl DataLog for PauseBeforeEnqueueLog {
        fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
            self.maybe_pause(payload);
            self.log.append(payload)
        }
        fn append_for_term(&self, payload: &[u8], term: LeaderTerm) -> Result<u64, DataError> {
            self.maybe_pause(payload);
            self.log.append_for_term(payload, term)
        }
        fn append_enqueue_for_term(
            &self,
            payload: &[u8],
            expected_term: Option<LeaderTerm>,
            unless_refused_since: Option<u64>,
        ) -> Result<(u64, u64), DataError> {
            self.maybe_pause(payload);
            self.log
                .append_enqueue_for_term(payload, expected_term, unless_refused_since)
        }
        fn append_enqueue_prefixed_for_term(
            &self,
            prefix: &[u8],
            payload: &[u8],
            expected_term: Option<LeaderTerm>,
            unless_refused_since: Option<u64>,
        ) -> Result<(u64, u64), DataError> {
            self.maybe_pause(payload);
            self.log.append_enqueue_prefixed_for_term(
                prefix,
                payload,
                expected_term,
                unless_refused_since,
            )
        }
        fn wait_synced(&self, sync_token: u64) -> Result<(), DataError> {
            self.log.wait_synced(sync_token)
        }
        fn wait_synced_index(&self, sync_token: u64) -> Result<u64, DataError> {
            self.log.wait_synced_index(sync_token)
        }
        fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
            self.log.append_batch(payloads)
        }
        fn replay_from(
            &self,
            from_index: u64,
        ) -> Result<Vec<rvisor_infra_data::DataLogEntry>, DataError> {
            self.log.replay_from(from_index)
        }
        fn leader_term(&self) -> LeaderTerm {
            self.log.leader_term()
        }
        fn advance_leader_term(&self, term: LeaderTerm) -> Result<LeaderTerm, DataError> {
            self.log.advance_leader_term(term)
        }
        fn last_index(&self) -> u64 {
            self.log.last_index()
        }
        fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
            self.log.compact_up_to(up_to_index)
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
        fn check_leader(&self) -> Result<(), DataError> {
            self.log.check_leader()
        }
        fn linearize_barrier(&self) -> Result<u64, DataError> {
            self.log.linearize_barrier()
        }
        fn actor_read_index(&self) -> Result<u64, DataError> {
            self.log.actor_read_index()
        }
        fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, DataError> {
            self.log.state_snapshot()
        }
        fn has_state_snapshot(&self) -> bool {
            self.log.has_state_snapshot()
        }
    }

    let cluster = RaftCluster::start_3node("aba-grant-fence", 2_000_000);
    let id_a = cluster.wait_for_leader(Duration::from_secs(10));
    let id_b = *cluster
        .replicas
        .keys()
        .find(|&&id| id != id_a)
        .expect("three voters");

    let paused_log_a = Arc::new(PauseBeforeEnqueueLog::new(
        cluster.replicas[&id_a].raft_log.clone(),
    ));
    let svc_a = DataService::open(
        DataServiceConfig::default(),
        paused_log_a.clone(),
        Arc::new(MemoryStore::new()),
        cluster.clock.clone(),
    )
    .unwrap();
    let oid = svc_a
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "aba"))
        .unwrap()
        .object_id;

    let mut all_services: Vec<&DataService> = vec![&svc_a];
    for replica in cluster.replicas.values() {
        all_services.push(&replica.svc);
    }
    let (job, signed) = placement_grants(
        &all_services,
        vec![rvisor_protocol::DataGrantEntry::new(
            oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_READ | rvisor_protocol::DATA_GRANT_OP_WRITE,
        )],
    );

    // Term T1 on leader A: admit epoch 1 and pause a durable CounterAdd after the fence check,
    // right before proposing to Raft.
    let old = svc_a.verify_grant(&signed(1), HOLDER).unwrap();
    let term_1 = paused_log_a.leader_term();
    paused_log_a.arm(COUNTER_ADD);

    let old_result = thread::scope(|scope| {
        let svc_a_ref = &svc_a;
        let writer = scope.spawn(move || {
            let mut body = BinWriter::new();
            body.write_u64(oid);
            body.write_i64(7);
            svc_a_ref
                .dispatch_frame_for_caller(
                    1,
                    Caller::Job(&old),
                    Opcode::CounterAdd,
                    FLAG_GRANT | FLAG_DURABLE,
                    1,
                    body.into_vec(),
                    &mut BinWriter::new(),
                )
                .0
        });

        paused_log_a.wait_until_paused(Duration::from_secs(5));

        // Move leadership A -> B (term T2) and commit epoch 2 on B.
        cluster.replicas[&id_a]
            .raft
            .transfer_leadership(Some(id_b), Duration::from_secs(10))
            .unwrap();
        wait_until(Duration::from_secs(10), "B leads in term > T1", || {
            let b = &cluster.replicas[&id_b];
            b.raft.is_leader() && b.raft_log.leader_term() > term_1 && b.raft.read_index().is_ok()
        });
        let term_2 = cluster.replicas[&id_b].raft_log.leader_term();
        assert!(term_2 > term_1);
        cluster.replicas[&id_b]
            .svc
            .verify_grant(&signed(2), HOLDER)
            .unwrap();

        // Wait for A's Raft actor to apply epoch 2, then move leadership B -> A (term T3).
        wait_until(Duration::from_secs(5), "A applied epoch 2", || {
            cluster.replicas[&id_a]
                .raft
                .query_state(move |sm| sm.service().highest_fence(job))
                .unwrap()
                .is_some_and(|f| f.epoch == 2)
        });
        cluster.replicas[&id_b]
            .raft
            .transfer_leadership(Some(id_a), Duration::from_secs(10))
            .unwrap();
        wait_until(
            Duration::from_secs(10),
            "A leads again in term > T2",
            || {
                let a = &cluster.replicas[&id_a];
                a.raft.is_leader()
                    && a.raft_log.leader_term() > term_2
                    && a.raft.read_index().is_ok()
            },
        );
        let term_3 = paused_log_a.leader_term();
        assert!(term_3 > term_2);

        // Release the paused epoch-1 write from T1 on A in T3; it must be rejected.
        paused_log_a.release();
        writer.join().unwrap()
    });

    assert!(
        matches!(
            old_result,
            Err(DataError::NotLeader { .. } | DataError::FencingTokenStale(_))
        ),
        "expected paused T1 write to be rejected in T3, got {old_result:?}"
    );

    // Every replica must have counter == 0 and highest_fence == epoch 2.
    let read_counter_from = move |svc: &DataService| -> i64 {
        let mut out = BinWriter::new();
        svc.dispatch_frame_for_caller(
            99,
            Caller::None,
            Opcode::CounterGet,
            rvisor_infra_data::FLAG_STALE_OK,
            1,
            oid.to_le_bytes().to_vec(),
            &mut out,
        )
        .0
        .unwrap();
        BinReader::new(out.as_slice()).read_i64().unwrap()
    };

    for (&node_id, replica) in &cluster.replicas {
        wait_until(
            Duration::from_secs(5),
            "replica caught up to epoch 2",
            || {
                replica
                    .raft
                    .query_state(move |sm| sm.service().highest_fence(job))
                    .unwrap()
                    .is_some_and(|f| f.epoch == 2)
            },
        );
        let (val, fence) = replica
            .raft
            .query_state(move |sm| {
                (
                    read_counter_from(sm.service()),
                    sm.service().highest_fence(job),
                )
            })
            .unwrap();
        assert_eq!(val, 0, "replica {node_id} applied stale T1 write");
        assert_eq!(fence.unwrap().epoch, 2);
    }

    // Replaying the committed log from scratch must contain no CounterAdd and leave counter == 0.
    let records = cluster.replicas[&id_a].raft_log.replay_from(1).unwrap();
    assert!(
        !records
            .iter()
            .any(|r| r.payload.first() == Some(&COUNTER_ADD)),
        "committed log must not contain the rejected T1 CounterAdd"
    );
    let replayed = DataService::open(
        DataServiceConfig::default(),
        cluster.replicas[&id_a].raft_log.clone(),
        Arc::new(MemoryStore::new()),
        cluster.clock.clone(),
    )
    .unwrap();
    assert_eq!(read_counter_from(&replayed), 0);
    assert_eq!(replayed.highest_fence(job).unwrap().epoch, 2);
}
