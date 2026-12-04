use super::*;

const WAL_CMD_COUNTER_ADD: u8 = 12;

/// The first read of a counter under `high`, started while a writer under an older placement is
/// stopped between its add's commit and its apply. Returns what the read answered and whether
/// it answered before the writer was let go.
fn first_read_after_a_handoff(
    svc: &DataService,
    oid: u64,
    low: &rvisor_infra_data::JobGrant,
    high: impl FnOnce() -> rvisor_infra_data::JobGrant + Send,
    pause: &PauseOnWalCmdLog,
) -> (i64, bool) {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_DURABLE, FLAG_GRANT, Opcode};
    thread::scope(|scope| {
        let write = scope.spawn(move || {
            let mut body = BinWriter::new();
            body.write_u64(oid);
            body.write_i64(7);
            svc.dispatch_frame_for_caller(
                1,
                Caller::Job(low),
                Opcode::CounterAdd,
                FLAG_GRANT | FLAG_DURABLE,
                1,
                body.into_vec(),
                &mut BinWriter::new(),
            )
            .0
            .unwrap();
        });
        pause.wait_until_paused(Duration::from_secs(5));
        let high = high();
        let (done, reply) = std::sync::mpsc::channel();
        scope.spawn(move || {
            let mut out = BinWriter::new();
            svc.dispatch_frame_for_caller(
                2,
                Caller::Job(&high),
                Opcode::CounterGet,
                FLAG_GRANT,
                1,
                oid.to_le_bytes().to_vec(),
                &mut out,
            )
            .0
            .unwrap();
            let _ = done.send(i64::from_le_bytes(out.as_slice().try_into().unwrap()));
        });
        let early = reply.recv_timeout(Duration::from_millis(250));
        pause.release();
        write.join().unwrap();
        match early {
            Ok(value) => (value, true),
            Err(_) => (reply.recv_timeout(Duration::from_secs(5)).unwrap(), false),
        }
    })
}

fn counter_grant_entry(oid: u64) -> Vec<rvisor_protocol::DataGrantEntry> {
    vec![rvisor_protocol::DataGrantEntry::new(
        oid,
        ObjectKind::Counter as u8,
        rvisor_protocol::DATA_GRANT_OP_READ | rvisor_protocol::DATA_GRANT_OP_WRITE,
    )]
}

#[test]
fn the_new_placements_first_read_waits_for_an_add_the_local_log_took_before_the_raise() {
    let dir = TempDirGuard::new("grant-handoff-read-local");
    let log = Arc::new(PauseOnWalCmdLog::on(
        LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    ));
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
    let (_, signed) = placement_grants(&[&svc], counter_grant_entry(oid));
    let low = svc.verify_grant(&signed(1), HOLDER).unwrap();
    log.arm_at(LogPause::Synced);
    let (first, early) = first_read_after_a_handoff(
        &svc,
        oid,
        &low,
        || svc.verify_grant(&signed(2), HOLDER).unwrap(),
        &log,
    );
    assert_eq!((first, early), (7, false));
    let records = log.replay_from(1).unwrap();
    let tail = &records[records.len() - 2..];
    assert_eq!(
        [tail[0].payload[0], tail[1].payload[0]],
        [WAL_CMD_COUNTER_ADD, 28]
    );
}

/// A Raft log that can stop a writer between its record's commit and its apply: at the first
/// question the service asks the log once the append has returned, which is after the job's
/// ordering lock is released and while the object's gate is still held.
struct PauseAfterRaftAppend {
    raft: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    pause: PauseOnWalCmdLog,
    appended_by: std::sync::Mutex<Option<(u8, thread::ThreadId)>>,
}

impl DataLog for PauseAfterRaftAppend {
    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        let index = self.raft.append(payload)?;
        if let Some(&cmd) = payload.first() {
            *self.appended_by.lock().unwrap() = Some((cmd, thread::current().id()));
        }
        Ok(index)
    }
    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        self.raft.append_batch(payloads)
    }
    fn replay_from(
        &self,
        from_index: u64,
    ) -> Result<Vec<rvisor_infra_data::DataLogEntry>, DataError> {
        self.raft.replay_from(from_index)
    }
    fn leader_term(&self) -> rvisor_protocol::LeaderTerm {
        self.raft.leader_term()
    }
    fn advance_leader_term(
        &self,
        term: rvisor_protocol::LeaderTerm,
    ) -> Result<rvisor_protocol::LeaderTerm, DataError> {
        self.raft.advance_leader_term(term)
    }
    fn last_index(&self) -> u64 {
        self.raft.last_index()
    }
    fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
        self.raft.compact_up_to(up_to_index)
    }
    fn flush(&self) -> Result<(), DataError> {
        self.raft.flush()
    }
    fn is_replicated(&self) -> bool {
        let appended = self
            .appended_by
            .lock()
            .unwrap()
            .take_if(|(_, by)| *by == thread::current().id());
        if let Some((cmd, _)) = appended {
            self.pause.pause(LogPause::Appended(cmd)).unwrap();
        }
        true
    }
    fn is_leader(&self) -> bool {
        self.raft.is_leader()
    }
    fn check_leader(&self) -> Result<(), DataError> {
        self.raft.check_leader()
    }
    fn linearize_barrier(&self) -> Result<u64, DataError> {
        self.raft.linearize_barrier()
    }
    fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, DataError> {
        self.raft.state_snapshot()
    }
}

#[test]
fn the_new_placements_first_read_waits_for_an_add_the_leader_committed_before_the_raise() {
    let mut cluster = RaftCluster::start_3node("grant-handoff-read-raft", 2_000_000);
    let leader = cluster.wait_for_leader(Duration::from_secs(10));
    let head = cluster.replicas.get_mut(&leader).unwrap();
    let oid = head
        .client()
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "ns", "c"))
        .unwrap()
        .object_id;
    head.server.take().unwrap().shutdown();
    let log = Arc::new(PauseAfterRaftAppend {
        raft: head.raft_log.clone(),
        pause: PauseOnWalCmdLog::new(),
        appended_by: Default::default(),
    });
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        cluster.clock.clone(),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let (_, signed) = placement_grants(&[&svc], counter_grant_entry(oid));
    let low = svc.verify_grant(&signed(1), HOLDER).unwrap();
    log.pause.arm_at(LogPause::Appended(WAL_CMD_COUNTER_ADD));
    let (first, early) = first_read_after_a_handoff(
        &svc,
        oid,
        &low,
        || svc.verify_grant(&signed(2), HOLDER).unwrap(),
        &log.pause,
    );
    assert_eq!((first, early), (7, false));
}

fn counter_get_for_grant(
    svc: &DataService,
    oid: u64,
    grant: &rvisor_infra_data::JobGrant,
) -> Result<i64, DataError> {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_GRANT, Opcode};
    let mut out = BinWriter::new();
    svc.dispatch_frame_for_caller(
        2,
        Caller::Job(grant),
        Opcode::CounterGet,
        FLAG_GRANT,
        1,
        oid.to_le_bytes().to_vec(),
        &mut out,
    )
    .0?;
    Ok(i64::from_le_bytes(out.as_slice().try_into().unwrap()))
}

fn delete_before_raise_scenario(
    svc: &DataService,
    oid: u64,
    low: &rvisor_infra_data::JobGrant,
    raise: impl FnOnce() -> rvisor_infra_data::JobGrant,
    pause: &PauseOnWalCmdLog,
) -> (Result<i64, DataError>, bool) {
    use rvisor_infra_data::{BinWriter, Caller, FLAG_DURABLE, FLAG_GRANT, Opcode};
    const WAL_CMD_DELETE_OBJECT: u8 = 2;

    let mut add_body = BinWriter::new();
    add_body.write_u64(oid);
    add_body.write_i64(7);
    svc.dispatch_frame_for_caller(
        1,
        Caller::Job(low),
        Opcode::CounterAdd,
        FLAG_GRANT | FLAG_DURABLE,
        1,
        add_body.into_vec(),
        &mut BinWriter::new(),
    )
    .0
    .unwrap();

    pause.arm_at(LogPause::Appended(WAL_CMD_DELETE_OBJECT));
    thread::scope(|scope| {
        let delete = scope.spawn(move || {
            let mut out = BinWriter::new();
            svc.dispatch_frame_for_caller(
                1,
                Caller::Job(low),
                Opcode::DeleteObject,
                FLAG_GRANT,
                1,
                oid.to_le_bytes().to_vec(),
                &mut out,
            )
            .0
            .unwrap();
        });
        pause.wait_until_paused(Duration::from_secs(5));
        let high = raise();
        let (done, reply) = std::sync::mpsc::channel();
        scope.spawn(move || {
            let _ = done.send(counter_get_for_grant(svc, oid, &high));
        });
        let early = reply.recv_timeout(Duration::from_millis(250));
        pause.release();
        delete.join().unwrap();
        match early {
            Ok(read) => (read, true),
            Err(_) => (reply.recv_timeout(Duration::from_secs(5)).unwrap(), false),
        }
    })
}

#[test]
fn the_new_placements_first_read_waits_for_a_delete_the_local_log_committed_before_the_raise() {
    const WAL_CMD_DELETE_OBJECT: u8 = 2;
    const WAL_CMD_FENCE_RAISE: u8 = 28;
    let dir = TempDirGuard::new("grant-handoff-delete-local");
    let log = Arc::new(PauseOnWalCmdLog::on(
        LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    ));
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(100)),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "d"))
        .unwrap()
        .object_id;
    let (_, signed) = placement_grants(
        &[&svc],
        vec![rvisor_protocol::DataGrantEntry::new(
            oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_READ
                | rvisor_protocol::DATA_GRANT_OP_WRITE
                | rvisor_protocol::DATA_GRANT_OP_DELETE,
        )],
    );
    let low = svc.verify_grant(&signed(1), HOLDER).unwrap();
    let (read, early) = delete_before_raise_scenario(
        &svc,
        oid,
        &low,
        || svc.verify_grant(&signed(2), HOLDER).unwrap(),
        &log,
    );
    assert!(
        !early,
        "the new placement's first read returned {read:?} before the deleter finished"
    );
    assert!(
        matches!(read, Err(DataError::NotFound(_))),
        "expected NotFound for deleted counter, got {read:?}"
    );
    let records = log.replay_from(1).unwrap();
    let tail = &records[records.len() - 2..];
    assert_eq!(
        [tail[0].payload[0], tail[1].payload[0]],
        [WAL_CMD_DELETE_OBJECT, WAL_CMD_FENCE_RAISE]
    );
}

#[test]
fn the_new_placements_first_read_waits_for_a_delete_the_leader_committed_before_the_raise() {
    let mut cluster = RaftCluster::start_3node("grant-handoff-delete-raft", 2_000_000);
    let leader = cluster.wait_for_leader(Duration::from_secs(10));
    let head = cluster.replicas.get_mut(&leader).unwrap();
    let oid = head
        .client()
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "ns", "d"))
        .unwrap()
        .object_id;
    head.server.take().unwrap().shutdown();
    let log = Arc::new(PauseAfterRaftAppend {
        raft: head.raft_log.clone(),
        pause: PauseOnWalCmdLog::new(),
        appended_by: Default::default(),
    });
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        cluster.clock.clone(),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let (_, signed) = placement_grants(
        &[&svc],
        vec![rvisor_protocol::DataGrantEntry::new(
            oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_READ
                | rvisor_protocol::DATA_GRANT_OP_WRITE
                | rvisor_protocol::DATA_GRANT_OP_DELETE,
        )],
    );
    let low = svc.verify_grant(&signed(1), HOLDER).unwrap();
    let (read, early) = delete_before_raise_scenario(
        &svc,
        oid,
        &low,
        || svc.verify_grant(&signed(2), HOLDER).unwrap(),
        &log.pause,
    );
    assert!(
        !early,
        "the new placement's first read returned {read:?} before the deleter finished"
    );
    assert!(
        matches!(read, Err(DataError::NotFound(_))),
        "expected NotFound for deleted counter, got {read:?}"
    );
}

#[test]
fn the_new_placements_first_read_waits_for_a_session_close_the_leader_committed_before_the_raise() {
    use rvisor_infra_data::{BinReader, BinWriter, Caller, FLAG_GRANT, Opcode};
    const WAL_CMD_SESSION_CLOSE: u8 = 23;

    let mut cluster = RaftCluster::start_3node("grant-handoff-session-close-raft", 2_000_000);
    let leader = cluster.wait_for_leader(Duration::from_secs(10));
    let head = cluster.replicas.get_mut(&leader).unwrap();
    let lock_oid = head
        .client()
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "ns", "l"))
        .unwrap()
        .object_id;
    head.server.take().unwrap().shutdown();
    let log = Arc::new(PauseAfterRaftAppend {
        raft: head.raft_log.clone(),
        pause: PauseOnWalCmdLog::new(),
        appended_by: Default::default(),
    });
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        cluster.clock.clone(),
    )
    .unwrap();
    svc.start_serving().unwrap();

    // Open a session, create an ephemeral counter under it, and acquire `lock_oid` for it.
    let mut open_body = BinWriter::new();
    open_body.write_u64(30_000);
    open_body.write_str("sess");
    let mut open_out = BinWriter::new();
    svc.dispatch_frame_for_conn(
        1,
        Opcode::OpenSession,
        0,
        1,
        open_body.into_vec(),
        &mut open_out,
    )
    .0
    .unwrap();
    let sid = BinReader::new(open_out.as_slice()).read_u64().unwrap();

    let eph_req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "ns", sid);
    let eph_oid = svc.create_or_open_internal(eph_req).unwrap().object_id;

    let holder_id = format!("session:{sid}");
    let mut acq_body = BinWriter::new();
    acq_body.write_u64(lock_oid);
    acq_body.write_str(&holder_id);
    acq_body.write_u8(rvisor_infra_data::LockMode::Exclusive as u8);
    acq_body.write_u64(30_000);
    acq_body.write_u32(0);
    let mut acq_out = BinWriter::new();
    svc.dispatch_frame_for_conn(
        1,
        Opcode::LockAcquire,
        0,
        2,
        acq_body.into_vec(),
        &mut acq_out,
    )
    .0
    .unwrap();
    let fencing_token = BinReader::new(acq_out.as_slice()).read_u64().unwrap();

    let mut grant_entries = vec![
        rvisor_protocol::DataGrantEntry::new(
            lock_oid,
            ObjectKind::Lock as u8,
            rvisor_protocol::DATA_GRANT_OP_READ | rvisor_protocol::DATA_GRANT_OP_WRITE,
        ),
        rvisor_protocol::DataGrantEntry::new(
            eph_oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_READ | rvisor_protocol::DATA_GRANT_OP_WRITE,
        ),
    ];
    grant_entries.sort_by_key(|e| (e.object_id, e.kind));
    let (_, signed) = placement_grants(&[&svc], grant_entries);
    let _low = svc.verify_grant(&signed(1), HOLDER).unwrap();

    log.pause.arm_at(LogPause::Appended(WAL_CMD_SESSION_CLOSE));
    let ((eph_read, eph_early), (lock_check, lock_early)) = thread::scope(|scope| {
        let (svc, pause, holder_id) = (&svc, &log.pause, holder_id.as_str());
        let close = scope.spawn(move || {
            let mut out = BinWriter::new();
            svc.dispatch_frame_for_conn(
                1,
                Opcode::CloseSession,
                0,
                3,
                sid.to_le_bytes().to_vec(),
                &mut out,
            )
            .0
            .unwrap();
        });
        pause.wait_until_paused(Duration::from_secs(5));

        let (eph_tx, eph_rx) = std::sync::mpsc::channel();
        let (lock_tx, lock_rx) = std::sync::mpsc::channel();
        let high_bytes = signed(2);
        scope.spawn(move || {
            let high = Arc::new(svc.verify_grant(&high_bytes, HOLDER).unwrap());
            let _ = eph_tx.send(counter_get_for_grant(svc, eph_oid, &high));
            let mut body = BinWriter::new();
            body.write_u64(lock_oid);
            body.write_str(holder_id);
            body.write_u64(fencing_token);
            let mut out = BinWriter::new();
            let res = svc
                .dispatch_frame_for_caller(
                    2,
                    Caller::Job(&high),
                    Opcode::LockCheck,
                    FLAG_GRANT,
                    2,
                    body.into_vec(),
                    &mut out,
                )
                .0;
            let _ = lock_tx.send(res);
        });

        let eph_first = eph_rx.recv_timeout(Duration::from_millis(250));
        let lock_first = lock_rx.recv_timeout(Duration::from_millis(50));
        pause.release();
        close.join().unwrap();

        let eph_res = match eph_first {
            Ok(v) => (v, true),
            Err(_) => (eph_rx.recv_timeout(Duration::from_secs(5)).unwrap(), false),
        };
        let lock_res = match lock_first {
            Ok(v) => (v, true),
            Err(_) => (lock_rx.recv_timeout(Duration::from_secs(5)).unwrap(), false),
        };
        (eph_res, lock_res)
    });

    assert!(
        !eph_early,
        "ephemeral counter read returned {eph_read:?} before session close finished"
    );
    assert!(
        matches!(eph_read, Err(DataError::NotFound(_))),
        "expected NotFound for closed session's ephemeral counter, got {eph_read:?}"
    );
    assert!(
        !lock_early,
        "lock check returned {lock_check:?} before session close finished"
    );
    assert!(
        lock_check.is_err(),
        "lock held by closed session should be released before the new placement's first read, got {lock_check:?}"
    );
}

fn ungranted_writer_before_raise(sweep_fence_cell: bool) -> (i64, bool) {
    use rvisor_infra_data::{BinWriter, FLAG_DURABLE, Opcode};
    let dir = TempDirGuard::new(if sweep_fence_cell {
        "grant-handoff-swept-cell"
    } else {
        "grant-handoff-ungranted-writer"
    });
    let log = Arc::new(PauseOnWalCmdLog::on(
        LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    ));
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(100)),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "s"))
        .unwrap()
        .object_id;
    let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(1).unwrap());
    assert!(svc.require_grants(DataGrantVerifier::new([issuer.active_public_key()]), "aud"));
    let signed = |job: u64, epoch: u64| {
        issuer
            .issue(&DataGrant {
                kid: 1,
                job_id: JobId::new(2, job),
                incarnation: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(epoch),
                worker_id: 1,
                not_after_unix_ms: u64::MAX / 2,
                ephemeral_kinds: 0,
                audience: "aud".into(),
                namespace: "ns".into(),
                holder: "spiffe://rvisor.test/region/r/worker/w-1".into(),
                entries: counter_grant_entry(oid),
            })
            .unwrap()
    };
    if sweep_fence_cell {
        for job in 1..=1023 {
            drop(svc.verify_grant(&signed(job, 1), HOLDER).unwrap());
        }
    }
    drop(svc.verify_grant(&signed(0, 1), HOLDER).unwrap());
    log.arm_at(LogPause::Synced);
    thread::scope(|scope| {
        let (svc, log) = (&svc, &log);
        let write = scope.spawn(move || {
            let mut body = BinWriter::new();
            body.write_u64(oid);
            body.write_i64(7);
            svc.dispatch_frame_for_conn(
                1,
                Opcode::CounterAdd,
                FLAG_DURABLE,
                1,
                body.into_vec(),
                &mut BinWriter::new(),
            )
            .0
            .unwrap();
        });
        log.wait_until_paused(Duration::from_secs(5));
        drop(svc.verify_grant(&signed(0, 2), HOLDER).unwrap());
        if sweep_fence_cell {
            drop(svc.verify_grant(&signed(5000, 1), HOLDER).unwrap());
        }
        let high = svc.verify_grant(&signed(0, 2), HOLDER).unwrap();
        let (done, reply) = std::sync::mpsc::channel();
        scope.spawn(move || {
            let _ = done.send(counter_get_for_grant(svc, oid, &high).unwrap());
        });
        let early = reply.recv_timeout(Duration::from_millis(250));
        log.release();
        write.join().unwrap();
        match early {
            Ok(value) => (value, true),
            Err(_) => (reply.recv_timeout(Duration::from_secs(5)).unwrap(), false),
        }
    })
}

#[test]
fn the_new_placements_first_read_waits_for_an_ungranted_writer_before_the_raise() {
    assert_eq!(ungranted_writer_before_raise(false), (7, false));
}

#[test]
fn the_new_placements_first_read_waits_after_its_fence_cell_is_swept() {
    assert_eq!(ungranted_writer_before_raise(true), (7, false));
}

// ---------------------------------------------------------------------------
// Test 8: Remote Global create pre-forward session check and post-home local failure (#2345)
// ---------------------------------------------------------------------------

type CreateAnswerHook = Arc<std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// Relays RVDT v2 frames between a forwarding region and its home peer. When a one-shot hook is
/// armed, it runs right after the home peer sends a complete `CreateOrOpenObject` (opcode `0x0006`)
/// response frame and before those bytes are delivered back to the forwarding region.
struct CreateAnswerInterceptRelay {
    sock_path: PathBuf,
    on_create_answer: CreateAnswerHook,
    stop: Arc<AtomicBool>,
    accept: Option<thread::JoinHandle<Vec<Pump>>>,
}

impl CreateAnswerInterceptRelay {
    fn spawn(sock_path: &Path, upstream: &Path) -> Self {
        let listener = UnixListener::bind(sock_path).expect("bind intercept relay socket");
        let on_create_answer: CreateAnswerHook = Arc::new(std::sync::Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let accept = {
            let on_create_answer = Arc::clone(&on_create_answer);
            let stop = Arc::clone(&stop);
            let upstream = upstream.to_path_buf();
            thread::spawn(move || {
                let mut pumps = Vec::new();
                for down in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(down) = down else { break };
                    let Ok(up) = UnixStream::connect(&upstream) else {
                        continue;
                    };
                    let clone = |s: &UnixStream| s.try_clone().expect("clone relay stream");
                    let (mut down_read, mut up_write) = (clone(&down), clone(&up));
                    pumps.push((
                        clone(&down),
                        thread::spawn(move || {
                            let _ = std::io::copy(&mut down_read, &mut up_write);
                            let _ = up_write.shutdown(Shutdown::Both);
                        }),
                    ));
                    let on_create_answer = Arc::clone(&on_create_answer);
                    pumps.push((
                        clone(&up),
                        thread::spawn(move || {
                            let (mut up, mut down) = (up, down);
                            let mut hdr = [0u8; 24];
                            while up.read_exact(&mut hdr).is_ok() {
                                let payload_len =
                                    u32::from_le_bytes([hdr[20], hdr[21], hdr[22], hdr[23]])
                                        as usize;
                                let mut payload = vec![0u8; payload_len];
                                if up.read_exact(&mut payload).is_err() {
                                    break;
                                }
                                let opcode = u16::from_le_bytes([hdr[8], hdr[9]]);
                                if opcode == 0x0006 {
                                    let cb = on_create_answer
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .take();
                                    if let Some(cb) = cb {
                                        cb();
                                    }
                                }
                                if down.write_all(&hdr).is_err()
                                    || down.write_all(&payload).is_err()
                                {
                                    break;
                                }
                            }
                            let _ = down.shutdown(Shutdown::Both);
                            let _ = up.shutdown(Shutdown::Both);
                        }),
                    ));
                }
                pumps
            })
        };
        Self {
            sock_path: sock_path.to_path_buf(),
            on_create_answer,
            stop,
            accept: Some(accept),
        }
    }

    fn arm_on_create_answer(&self, f: impl FnOnce() + Send + 'static) {
        *self
            .on_create_answer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
    }
}

impl Drop for CreateAnswerInterceptRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.sock_path);
        let pumps = self.accept.take().and_then(|accept| accept.join().ok());
        let pumps: Vec<Pump> = pumps.into_iter().flatten().collect();
        for (stream, _) in &pumps {
            let _ = stream.shutdown(Shutdown::Both);
        }
        for (_, pump) in pumps {
            let _ = pump.join();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

#[test]
fn remote_global_ephemeral_create_refuses_missing_local_session_before_forwarding() {
    let dir = TempDirGuard::new("remote-create-missing-session");
    let east_sock = dir.path().join("us-east.sock");
    let west_sock = dir.path().join("us-west.sock");
    let east_uri = format!("unix://{}", east_sock.display());
    let west_uri = format!("unix://{}", west_sock.display());

    let (_east_svc, east_srv) = spawn_wal_region(
        "us-east",
        1,
        &dir.path().join("east-wal"),
        &east_sock,
        HashMap::new(),
        3,
    );
    let (_west_svc, west_srv) = spawn_wal_region(
        "us-west",
        2,
        &dir.path().join("west-wal"),
        &west_sock,
        HashMap::from([("us-east".into(), east_uri.clone())]),
        3,
    );

    // Session 1 exists at home (us-east) only, not on away (us-west).
    let mut east_cli = connect_client(&east_uri);
    let (east_sid, _) = east_cli.open_session(60_000, "home-only").unwrap();
    assert_eq!(east_sid, 1);

    let mut west_cli = connect_client(&west_uri);
    let mut ctr_req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "global-ns", east_sid);
    ctr_req.consistency = Consistency::Global;
    ctr_req.home_region = "us-east".into();

    // First and repeated attempts must fail locally with definite NotFound and leave zero objects
    // at home.
    for attempt in 1..=2 {
        let err = west_cli.create_or_open(&ctr_req).unwrap_err();
        assert!(
            matches!(err, DataError::NotFound(_)) && !err.outcome_unknown(),
            "attempt {attempt}: expected definite NotFound, got {err:?}"
        );
        let home_objs = east_cli.list_objects("global-ns", None).unwrap();
        assert!(
            home_objs.is_empty(),
            "attempt {attempt}: home must not have created any orphan objects, found {home_objs:?}"
        );
    }

    assert_eq!(east_cli.close_session(east_sid).unwrap(), 0);
    west_srv.shutdown();
    east_srv.shutdown();
}

#[test]
fn remote_global_ephemeral_create_returns_timeout_when_local_session_closes_after_home_creates() {
    let dir = TempDirGuard::new("remote-create-session-race");
    let east_sock = dir.path().join("us-east.sock");
    let west_sock = dir.path().join("us-west.sock");
    let relay_sock = dir.path().join("relay.sock");
    let east_uri = format!("unix://{}", east_sock.display());
    let west_uri = format!("unix://{}", west_sock.display());
    let relay_uri = format!("unix://{}", relay_sock.display());

    let (_east_svc, east_srv) = spawn_wal_region(
        "us-east",
        1,
        &dir.path().join("east-wal"),
        &east_sock,
        HashMap::new(),
        3,
    );
    let relay = CreateAnswerInterceptRelay::spawn(&relay_sock, &east_sock);
    let (_west_svc, west_srv) = spawn_wal_region(
        "us-west",
        2,
        &dir.path().join("west-wal"),
        &west_sock,
        HashMap::from([("us-east".into(), relay_uri)]),
        u32::MAX,
    );

    // Open session 1 on both home and away so pre-forward validation succeeds.
    let mut east_cli = connect_client(&east_uri);
    let (east_sid, _) = east_cli.open_session(60_000, "shared-session").unwrap();
    let mut west_cli = connect_client(&west_uri);
    let (west_sid, _) = west_cli.open_session(60_000, "shared-session").unwrap();
    assert_eq!(east_sid, 1);
    assert_eq!(west_sid, 1);

    // Close session 1 on away after home has created the object and answered, before away attaches.
    let west_uri_cb = west_uri.clone();
    relay.arm_on_create_answer(move || {
        let mut killer = connect_client(&west_uri_cb);
        killer
            .close_session(west_sid)
            .expect("close away session before local attach");
    });

    let mut ctr_req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "global-ns", west_sid);
    ctr_req.consistency = Consistency::Global;
    ctr_req.home_region = "us-east".into();

    let err = west_cli.create_or_open(&ctr_req).unwrap_err();
    assert!(
        matches!(err, DataError::Timeout(_)) && err.outcome_unknown(),
        "post-home local attachment failure must be unknown (Timeout), got {err:?}"
    );

    // Home did create the object before away failed to attach it.
    let home_objs = east_cli.list_objects("global-ns", None).unwrap();
    assert_eq!(
        home_objs.len(),
        1,
        "home should hold the created object, found {home_objs:?}"
    );

    west_srv.shutdown();
    drop(relay);
    east_srv.shutdown();
}

#[test]
fn remote_global_named_create_returns_timeout_when_local_kind_conflicts_after_home_creates() {
    let dir = TempDirGuard::new("remote-create-kind-race");
    let east_sock = dir.path().join("us-east.sock");
    let west_sock = dir.path().join("us-west.sock");
    let relay_sock = dir.path().join("relay.sock");
    let east_uri = format!("unix://{}", east_sock.display());
    let west_uri = format!("unix://{}", west_sock.display());
    let relay_uri = format!("unix://{}", relay_sock.display());

    let (_east_svc, east_srv) = spawn_wal_region(
        "us-east",
        1,
        &dir.path().join("east-wal"),
        &east_sock,
        HashMap::new(),
        3,
    );
    let relay = CreateAnswerInterceptRelay::spawn(&relay_sock, &east_sock);
    let (_west_svc, west_srv) = spawn_wal_region(
        "us-west",
        2,
        &dir.path().join("west-wal"),
        &west_sock,
        HashMap::from([("us-east".into(), relay_uri)]),
        u32::MAX,
    );

    // After home creates the Global Counter, insert a conflicting local Dict of the same name on
    // away before away receives home's reply.
    let west_uri_cb = west_uri.clone();
    relay.arm_on_create_answer(move || {
        let mut racer = connect_client(&west_uri_cb);
        let dict_req = CreateOrOpenReq::named(ObjectKind::Dict, "global-ns", "shared");
        racer
            .create_or_open(&dict_req)
            .expect("create conflicting local Dict before remote reply arrives");
    });

    let mut west_cli = connect_client(&west_uri);
    let mut ctr_req = CreateOrOpenReq::named(ObjectKind::Counter, "global-ns", "shared");
    ctr_req.consistency = Consistency::Global;
    ctr_req.home_region = "us-east".into();

    let err = west_cli.create_or_open(&ctr_req).unwrap_err();
    assert!(
        matches!(err, DataError::Timeout(_)) && err.outcome_unknown(),
        "post-home local KindMismatch must be unknown (Timeout), got {err:?}"
    );

    let mut east_cli = connect_client(&east_uri);
    let home_objs = east_cli
        .list_objects("global-ns", Some(ObjectKind::Counter))
        .unwrap();
    assert_eq!(
        home_objs.len(),
        1,
        "home should hold the created Global Counter, found {home_objs:?}"
    );

    west_srv.shutdown();
    drop(relay);
    east_srv.shutdown();
}
