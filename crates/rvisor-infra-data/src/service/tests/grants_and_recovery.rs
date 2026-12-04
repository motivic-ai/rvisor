use super::*;

fn grant_at(job_id: JobId, incarnation: u64, epoch: u64) -> DataGrant {
    DataGrant {
        kid: 1,
        job_id,
        incarnation,
        attempt: rvisor_protocol::Attempt(1),
        epoch: rvisor_protocol::PlacementEpoch(epoch),
        worker_id: 1,
        not_after_unix_ms: u64::MAX,
        ephemeral_kinds: 0,
        audience: "a".into(),
        namespace: "ns".into(),
        holder: "spiffe://t/region/r/worker/w".into(),
        entries: Vec::new(),
    }
}

#[test]
fn a_fence_raised_without_a_session_is_in_the_snapshot_with_its_incarnation() {
    let svc = DataService::open(
        DataServiceConfig {
            time_durable_writes: true,
            ..DataServiceConfig::default()
        },
        Arc::new(LocalWalDataLog::in_memory()),
        Arc::new(MemoryStore::new()),
        Arc::new(SystemClock::new()),
    )
    .unwrap();
    let job = JobId::new(1, 7);
    svc.admit_grant(grant_at(job, 2, 1)).expect("admit");
    let fence = JobFence {
        incarnation: 2,
        epoch: 1,
    };
    assert_eq!(svc.highest_fence(job), Some(fence));
    assert_eq!(svc.durable_timing().commits, 1);
    // The same pair again, as on a placement's second connection, commits nothing.
    svc.admit_grant(grant_at(job, 2, 1)).expect("the same pair");
    assert_eq!(svc.durable_timing().commits, 1);

    let encoded = svc.encode_snapshot(5, LeaderTerm(1)).expect("encode");
    assert_eq!(svc.estimated_snapshot_bytes(), encoded.len());
    let restored = DataService::in_memory();
    restored.restore_snapshot(&encoded).expect("restore");
    assert_eq!(restored.highest_fence(job), Some(fence));
    assert_eq!(restored.highest_fence(JobId::new(1, 8)), None);
}

/// A member that installs a snapshot learns of a raise it never applied as a log entry.
#[test]
fn a_restored_snapshot_with_a_higher_fence_stops_a_handle_admitted_before_it() {
    let job = JobId::new(1, 7);
    let ahead = DataService::in_memory();
    ahead.admit_grant(grant_at(job, 1, 2)).expect("admit");
    let encoded = ahead.encode_snapshot(5, LeaderTerm(1)).expect("encode");

    let svc = DataService::in_memory();
    let handle = svc.admit_grant(grant_at(job, 1, 1)).expect("admit");
    let other = svc
        .admit_grant(grant_at(JobId::new(1, 8), 1, 1))
        .expect("admit");
    svc.check_grant_fence(&handle).expect("at the fence");

    svc.restore_snapshot(&encoded).expect("restore");
    let err = svc.check_grant_fence(&handle).unwrap_err();
    assert!(matches!(err, DataError::FencingTokenStale(_)), "{err:?}");
    svc.check_grant_fence(&other)
        .expect("the snapshot has no fence for this job");
    assert_eq!(
        svc.grant_refusals(),
        GrantRefusals {
            expired: 0,
            fenced: 1
        }
    );
}

#[test]
fn grant_refuses_outbound_create_before_installing_a_proxy() {
    let home = Arc::new(DataService::in_memory());
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&home))
        .unwrap()
        .spawn();
    let home_region = &home.config().region_name;
    let proxy = DataService::open(
        DataServiceConfig {
            region_name: "proxy".into(),
            remote_regions: HashMap::from([(home_region.clone(), server.bound_addr().to_string())]),
            ..DataServiceConfig::default()
        },
        Arc::new(LocalWalDataLog::in_memory()),
        Arc::new(MemoryStore::new()),
        Arc::new(SystemClock::new()),
    )
    .unwrap();
    let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "ns", "c");
    req.consistency = Consistency::Global;
    req.home_region = home_region.clone();
    let grant = JobGrant::new(grant_at(JobId::new(1, 7), 1, 1));
    let mut ctx = RequestCtx::for_caller(Caller::Job(&grant));
    let err = proxy
        .create_or_open_entry(&mut ctx, req)
        .map(|(_, resp)| resp)
        .unwrap_err();
    assert!(
        matches!(&err, DataError::Unauthorized(msg) if msg.contains(home_region)),
        "{err:?}"
    );
    for svc in [&*home, &proxy] {
        assert_eq!(svc.catalog.read().unwrap().get_by_name("ns", "c"), None);
    }
}

#[test]
fn a_grant_ending_during_a_blob_read_preserves_the_message_cursor_and_dict_value() {
    let clock = Arc::new(crate::ManualClock::new(10));
    let svc = DataService::open(
        DataServiceConfig {
            blob_spill_threshold: 1,
            ..Default::default()
        },
        Arc::new(LocalWalDataLog::in_memory()),
        crate::test_support::advancing_blob_store(&clock, 1),
        clock.clone(),
    )
    .unwrap();
    let mut grant = grant_at(JobId::new(0, 5), 1, 1);
    grant.not_after_unix_ms = 10;
    let grant = svc.admit_grant(grant).unwrap();
    let check = svc.mutation_check(Caller::Job(&grant));
    let spilled = svc.spiller.store_slice(b"original").unwrap();
    let mut out = BinWriter::new();
    for auto_ack in [false, true] {
        clock.set_ms(10);
        let queue = QueueObject::new(false, 0, 0);
        queue.put_batch(vec![spilled.clone()], 0, clock.as_ref());
        let err = queue
            .get_into_writer_checked(
                check,
                "stale",
                1,
                0,
                3_600_000,
                auto_ack,
                clock.as_ref(),
                &svc.spiller,
                &svc.shutdown,
                None,
                &mut out,
            )
            .unwrap_err();
        assert!(matches!(err, DataError::Unauthorized(_)));
        assert_eq!(queue.stats(clock.now_unix_ms()).queued, 1);
        assert_eq!(queue.stats(clock.now_unix_ms()).in_flight, 0);
    }
    let ring = RingObject::new(10, 1024);
    ring.append_batch(vec![spilled.clone()]);
    for reader in ["reader", ""] {
        clock.set_ms(10);
        assert!(matches!(
            ring.fetch_into_writer_checked(
                check,
                reader,
                0,
                1,
                0,
                0,
                &svc.spiller,
                &svc.shutdown,
                None,
                &mut out
            ),
            Err(DataError::Unauthorized(_))
        ));
    }
    let read = ring
        .fetch("reader", u64::MAX, 1, 0, 0, &svc.spiller, &svc.shutdown)
        .unwrap();
    assert_eq!(read.items[0].payload, b"original");
    clock.set_ms(10);
    let dict = DictObject::new(Consistency::Regional, 1);
    dict.put_batch(vec![(b"k".to_vec(), spilled)], 10);
    assert!(matches!(
        dict.cas_with_stored_checked(
            check,
            b"k".to_vec(),
            Some(b"original"),
            None,
            None,
            10,
            &svc.spiller
        ),
        Err(DataError::Unauthorized(_))
    ));
    assert_eq!(dict.len(), 1);
    assert_eq!(svc.grant_refusals().expired, 5);
}

/// The clock crosses expiry either at object lookup or after lookup, at the unlogged change.
/// DataService is driven directly so no listener or reaper samples this clock.
#[test]
fn unlogged_object_changes_check_the_grant_after_lookup() {
    struct ClockAtLookup(AtomicUsize);
    impl Clock for ClockAtLookup {
        fn now_unix_ms(&self) -> u64 {
            if self.0.fetch_add(1, Ordering::Relaxed) < 2 {
                1
            } else {
                2
            }
        }
    }
    use Opcode::*;
    let clock = Arc::new(ClockAtLookup(AtomicUsize::new(0)));
    let svc = DataService::open(
        DataServiceConfig::default(),
        Arc::new(LocalWalDataLog::in_memory()),
        Arc::new(MemoryStore::new()),
        clock.clone(),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let mut missed = Vec::new();
    for (kind, ops) in [
        (ObjectKind::Ring, &[RingAppend, RingFetch, RingSeek][..]),
        (
            ObjectKind::Queue,
            &[QueuePut, QueueGet, QueueAck, QueueNack],
        ),
        (
            ObjectKind::Dict,
            &[
                DictPut,
                DictDelete,
                DictCas,
                DictTx,
                DictClear,
                DictLen,
                DeleteObject,
            ],
        ),
        (ObjectKind::Counter, &[CounterAdd, CounterSet, CounterCas]),
    ] {
        let id = svc
            .create_or_open_internal(CreateOrOpenReq::ephemeral(kind, "ns", 0))
            .unwrap()
            .object_id;
        let mut grant = grant_at(JobId::new(0, 5), 1, 1);
        grant.not_after_unix_ms = 1;
        grant.entries.push(rvisor_protocol::DataGrantEntry::new(
            id,
            kind as u8,
            rvisor_protocol::DATA_GRANT_OP_READ
                | rvisor_protocol::DATA_GRANT_OP_WRITE
                | rvisor_protocol::DATA_GRANT_OP_DELETE,
        ));
        let grant = svc.admit_grant(grant).unwrap();
        for &op in ops {
            let mut frame = BinWriter::new();
            frame.write_u64(id);
            match op {
                RingAppend | QueuePut | DictPut => {
                    if op == QueuePut {
                        frame.write_u64(0);
                    }
                    frame.write_u32(1);
                    if op == DictPut {
                        frame.write_bytes(b"k");
                    }
                    frame.write_bytes(b"value");
                }
                RingFetch | RingSeek => {
                    frame.write_str("reader");
                    frame.write_u64(0);
                    if op == RingFetch {
                        for value in [1, 0, 0] {
                            frame.write_u32(value);
                        }
                    }
                }
                QueueGet => {
                    frame.write_str("consumer");
                    frame.write_u32(1);
                    frame.write_u32(0);
                    frame.write_u64(0);
                    frame.write_u8(1);
                }
                QueueAck | QueueNack => {
                    frame.write_u32(1);
                    frame.write_u64(1);
                }
                DictDelete => {
                    frame.write_u32(1);
                    frame.write_bytes(b"k");
                }
                DictCas => {
                    frame.write_bytes(b"k");
                    frame.write_opt_bytes(None);
                    frame.write_opt_bytes(Some(b"new"));
                }
                DictTx => {
                    frame.write_u32(0);
                    frame.write_u32(1);
                    frame.write_u8(1);
                    frame.write_bytes(b"k");
                    frame.write_bytes(b"v");
                }
                DictClear | DictLen | DeleteObject => {}
                CounterAdd | CounterSet => frame.write_i64(1),
                CounterCas => {
                    frame.write_i64(0);
                    frame.write_i64(1);
                }
                _ => unreachable!(),
            }
            for already_read in [0, 1] {
                if op == DictLen && already_read == 0 {
                    continue; // A pure read has no mutation check.
                }
                let before = svc.grant_refusals().expired;
                clock.0.store(already_read, Ordering::Relaxed);
                let (result, _) = svc.dispatch_frame_for_caller(
                    1,
                    Caller::Job(&grant),
                    op,
                    FLAG_GRANT,
                    1,
                    frame.as_slice().to_vec(),
                    &mut BinWriter::new(),
                );
                if !matches!(result, Err(DataError::Unauthorized(_)))
                    || svc.grant_refusals().expired != before + 1
                {
                    missed.push((op, already_read, result));
                }
            }
        }
    }
    assert!(missed.is_empty(), "{missed:?}");
}

#[test]
fn serial_and_pipelined_wal_handoffs_refuse_a_superseded_caller() {
    let svc = DataService::in_memory();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "c"))
        .unwrap()
        .object_id;
    let entry = svc.lookup_object_unchecked(oid).unwrap();
    let job = JobId::new(4, 8);
    let low = svc.admit_grant(grant_at(job, 1, 1)).unwrap();
    svc.admit_grant(grant_at(job, 1, 2)).unwrap();
    let before = svc.log.last_index();
    let mut ctx = RequestCtx::for_caller(Caller::Job(&low));
    assert!(matches!(
        svc.commit_wal_bytes(&mut ctx, &[WAL_CMD_COUNTER_ADD]),
        Err(DataError::FencingTokenStale(_))
    ));
    assert!(matches!(
        svc.commit_ordered_durable(&mut ctx, &entry, &[WAL_CMD_COUNTER_ADD], || ()),
        Err(DataError::FencingTokenStale(_))
    ));
    assert_eq!(svc.log.last_index(), before);
    assert_eq!(svc.grant_refusals().fenced, 2);
}

#[test]
fn grant_cancel_stream_only_reaches_waiters_on_its_own_connection() {
    let svc = DataService::in_memory();
    let job = JobId::new(2, 9);
    let low = svc.admit_grant(grant_at(job, 1, 1)).unwrap();
    let current = svc.admit_grant(grant_at(job, 1, 2)).unwrap();
    let waiter = svc.register_stream_cancel(42, 7).unwrap();
    let cancel = |conn, grant: &JobGrant| {
        let mut out = BinWriter::new();
        svc.dispatch_frame_for_caller(
            conn,
            Caller::Job(grant),
            Opcode::CancelStream,
            FLAG_GRANT,
            1,
            7u64.to_le_bytes().to_vec(),
            &mut out,
        )
        .0?;
        Ok(out.into_vec())
    };
    assert!(matches!(
        cancel(42, &low),
        Err(DataError::FencingTokenStale(_))
    ));
    assert_eq!(cancel(41, &current).unwrap(), [0]);
    assert!(!waiter.flag.load(Ordering::Acquire));
    assert_eq!(cancel(42, &current).unwrap(), [1]);
    assert!(waiter.flag.load(Ordering::Acquire));
}

thread_local! {
    static BEFORE_SAMPLE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = Default::default();
}

pub(in crate::service) fn before_grant_counter_sample() {
    if let Some(callback) = BEFORE_SAMPLE.take() {
        callback();
    }
}

#[test]
fn replay_cannot_pair_an_old_grant_with_the_new_counter() {
    let svc = DataService::in_memory();
    let job = JobId::new(4, 8);
    svc.admit_grant(grant_at(job, 1, 1)).unwrap();
    let (start, compare) = std::sync::mpsc::channel();
    let (applied, sample) = std::sync::mpsc::channel();
    let handle = std::thread::scope(|scope| {
        let svc = &svc;
        scope.spawn(move || {
            compare.recv_timeout(Duration::from_secs(5)).unwrap();
            let mut w = BinWriter::new();
            w.write_u8(WAL_CMD_FENCE_RAISE);
            w.write_u16(job.shard);
            for value in [job.sequence, 1, 2, 100] {
                w.write_u64(value);
            }
            svc.apply_wal_command(w.as_slice(), None, SessionReplayMode::Strict)
                .unwrap();
            let _ = applied.send(());
        });
        BEFORE_SAMPLE.set(Some(Box::new(move || {
            start.send(()).unwrap();
            // With admission holding the job lock, replay completes only after the sample.
            let _ = sample.recv_timeout(Duration::from_millis(250));
        })));
        svc.admit_grant(grant_at(job, 1, 1)).unwrap()
    });
    assert_eq!(svc.highest_fence(job).unwrap().epoch, 2);
    for _ in 0..2 {
        assert!(matches!(
            svc.check_grant_fence(&handle),
            Err(DataError::FencingTokenStale(_))
        ));
    }
}

#[test]
fn a_checked_counter_add_cannot_be_ordered_after_the_raise() {
    thread_local! { static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
    struct PausingClock(
        std::sync::mpsc::SyncSender<()>,
        Mutex<std::sync::mpsc::Receiver<()>>,
    );
    impl Clock for PausingClock {
        fn now_unix_ms(&self) -> u64 {
            if std::thread::current().name() == Some("old-counter-writer") {
                let n = READS.with(|c| {
                    let n = c.get() + 1;
                    c.set(n);
                    n
                });
                if n == 2 {
                    self.0.send(()).unwrap();
                    self.1
                        .lock()
                        .unwrap()
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .unwrap();
                }
            }
            100
        }
    }
    let (pause, paused) = std::sync::mpsc::sync_channel(1);
    let (resume, go) = std::sync::mpsc::channel();
    let log = Arc::new(LocalWalDataLog::in_memory());
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(PausingClock(pause, Mutex::new(go))),
    )
    .unwrap();
    svc.start_serving().unwrap();
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "c"))
        .unwrap()
        .object_id;
    svc.ensure_object_logged(
        &mut RequestCtx::default(),
        &svc.lookup_object_unchecked(oid).unwrap(),
    )
    .unwrap();
    let job = JobId::new(4, 8);
    let mut g = grant_at(job, 1, 1);
    g.entries.push(rvisor_protocol::DataGrantEntry::new(
        oid,
        ObjectKind::Counter as u8,
        rvisor_protocol::DATA_GRANT_OP_WRITE,
    ));
    let low = svc.admit_grant(g).unwrap();
    std::thread::scope(|scope| {
        let svc = &svc;
        let w = std::thread::Builder::new()
            .name("old-counter-writer".into())
            .spawn_scoped(scope, move || {
                let mut body = BinWriter::new();
                body.write_u64(oid);
                body.write_i64(7);
                let mut out = BinWriter::new();
                svc.dispatch_frame_for_caller(
                    1,
                    Caller::Job(&low),
                    Opcode::CounterAdd,
                    FLAG_GRANT | FLAG_DURABLE,
                    1,
                    body.as_slice().to_vec(),
                    &mut out,
                )
                .0
            })
            .unwrap();
        paused
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let mut newer = grant_at(job, 1, 2);
        newer.entries.push(rvisor_protocol::DataGrantEntry::new(
            oid,
            ObjectKind::Counter as u8,
            rvisor_protocol::DATA_GRANT_OP_READ,
        ));
        let newer = svc.admit_grant(newer).unwrap();
        let read = || {
            let mut out = BinWriter::new();
            svc.dispatch_frame_for_caller(
                2,
                Caller::Job(&newer),
                Opcode::CounterGet,
                FLAG_GRANT,
                1,
                oid.to_le_bytes().to_vec(),
                &mut out,
            )
            .0
            .unwrap();
            BinReader::new(out.as_slice()).read_i64().unwrap()
        };
        let first = read();
        let before = log.last_index();
        resume.send(()).unwrap();
        let result = w.join().unwrap();
        assert_eq!(first, 0);
        assert_eq!(read(), 0);
        assert_eq!(log.last_index(), before);
        assert!(matches!(result, Err(DataError::FencingTokenStale(_))));
    });
}

#[test]
fn sweep_keeps_live_cells_and_recreates_dead_ones() {
    let svc = DataService::in_memory();
    let live_job = JobId::new(0, 0);
    let dead_job = JobId::new(0, 1);
    let live = svc.admit_grant(grant_at(live_job, 1, 1)).unwrap();
    for j in 1..=1024 {
        svc.admit_grant(grant_at(JobId::new(0, j), 1, 1)).unwrap();
    }
    let cells = svc.grant_fences.lock().unwrap();
    assert!(cells.contains_key(&live_job));
    assert!(!cells.contains_key(&dead_job));
    drop(cells);
    let from_new_cell = svc.admit_grant(grant_at(dead_job, 1, 1)).unwrap();
    for job in [live_job, dead_job] {
        svc.admit_grant(grant_at(job, 2, 0)).unwrap();
    }
    for h in [live, from_new_cell] {
        assert!(matches!(
            svc.check_grant_fence(&h),
            Err(DataError::FencingTokenStale(_))
        ));
    }
}

#[test]
fn old_wire_wal_snapshot_and_wrong_lengths_are_refused() {
    let svc = DataService::in_memory();
    let job = JobId::new(1, 7);
    let mut old = BinWriter::new();
    old.write_u64(1000);
    old.write_u32(1);
    old.write_u64(7);
    old.write_u64(9);
    assert!(
        svc.handle_session_open_fenced(
            &mut RequestCtx::default(),
            old.as_slice(),
            &mut BinWriter::new(),
        )
        .is_err()
    );
    let mut wal = BinWriter::new();
    wal.write_u8(WAL_CMD_SESSION_OPEN_FENCED);
    for x in [1, 1000, 1100] {
        wal.write_u64(x);
    }
    wal.write_u16(1);
    wal.write_u64(7);
    wal.write_u64(9);
    wal.write_u64(100);
    assert!(
        svc.apply_wal_command(wal.as_slice(), None, SessionReplayMode::Strict)
            .is_err()
    );
    let mut raise = BinWriter::new();
    raise.write_u8(WAL_CMD_FENCE_RAISE);
    raise.write_u16(1);
    for x in [7, 1, 9, 100] {
        raise.write_u64(x);
    }
    for n in 0..raise.as_slice().len() {
        assert!(
            svc.apply_wal_command(&raise.as_slice()[..n], None, SessionReplayMode::Strict)
                .is_err(),
            "prefix {n}"
        );
    }
    raise.write_u8(0);
    assert!(
        svc.apply_wal_command(raise.as_slice(), None, SessionReplayMode::Strict)
            .is_err()
    );
    assert_eq!(svc.highest_fence(job), None);
    let mut snap = svc.encode_snapshot(0, LeaderTerm(1)).unwrap();
    snap[4..6].copy_from_slice(&3u16.to_le_bytes());
    let end = snap.len() - 4;
    let crc = crc32c(&snap[..end]);
    snap[end..].copy_from_slice(&crc.to_le_bytes());
    assert!(
        matches!(svc.restore_snapshot(&snap), Err(DataError::InvalidFrame(s)) if s.contains("unsupported data snapshot version"))
    );
}

#[test]
fn dispatch_durable_burst_refused_before_start_serving() {
    let svc = DataService::open(
        DataServiceConfig::default(),
        Arc::new(LocalWalDataLog::in_memory()),
        Arc::new(MemoryStore::new()),
        Arc::new(SystemClock::new()),
    )
    .unwrap();
    let mut add = BinWriter::with_capacity(16);
    add.write_u64(1);
    add.write_i64(1);
    let payload = add.into_vec();
    let hdr = FrameHeader::request(Opcode::CounterAdd, FLAG_DURABLE, 1, payload.len() as u32);
    let mut frames = vec![BufferedBurstFrame { hdr, payload }];
    let mut results = Vec::new();
    svc.dispatch_durable_burst(0, Caller::None, &mut frames, &mut results);
    assert_eq!(results.len(), 1);
    assert!(
        matches!(results[0].1, Err(DataError::InternalError(_))),
        "dispatch_durable_burst before start_serving must be refused, got: {:?}",
        results[0].1
    );
}

#[test]
fn remove_session_objects_skips_reused_object_id() {
    let svc = DataService::open(
        DataServiceConfig::default(),
        Arc::new(LocalWalDataLog::in_memory()),
        Arc::new(MemoryStore::new()),
        Arc::new(crate::ManualClock::new(1_000)),
    )
    .unwrap();
    svc.start_serving().unwrap();

    let (s1, s2) = {
        let mut sessions = svc.sessions.lock().unwrap();
        let (s1, _) = sessions.open(60_000, "s1".into(), 1_000);
        let (s2, _) = sessions.open(60_000, "s2".into(), 1_000);
        (s1, s2)
    };
    let named_oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "ns", "keep"))
        .unwrap()
        .object_id;
    let s2_oid = svc
        .create_or_open_internal(CreateOrOpenReq::ephemeral(ObjectKind::Counter, "ns", s2))
        .unwrap()
        .object_id;

    // Simulate stale session s1 still referencing object IDs now owned by a named object and s2.
    {
        let mut sessions = svc.sessions.lock().unwrap();
        sessions.attach_ephemeral(s1, named_oid, 1_000).unwrap();
        sessions.attach_ephemeral(s1, s2_oid, 1_000).unwrap();
    }

    let removed = svc.remove_session_objects(s1);
    assert!(
        removed.is_empty(),
        "stale session close must not unlink objects owned by another object/session"
    );
    assert!(svc.lookup_object_unchecked(named_oid).is_ok());
    assert!(svc.lookup_object_unchecked(s2_oid).is_ok());
}
