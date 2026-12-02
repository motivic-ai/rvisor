//! Exercise unwinding in the interval after real submission and before the waiter starts.
use super::*;
use rvisor_infra_log::raft::{ClusterConfig, RaftConfig, WalDurability};

fn raft_service(snapshot: bool) -> (Arc<RaftNode<DataRaftStateMachine>>, DataService) {
    let voters = ClusterConfig::voters_only(vec![(1, "127.0.0.1:0".parse().unwrap())]);
    let node = Arc::new(
        RaftNode::spawn(
            RaftConfig::new(1, voters, WalDurability::InMemory, None),
            DataRaftStateMachine::default(),
            None,
        )
        .unwrap(),
    );
    let until = Instant::now() + Duration::from_secs(8);
    while !node.is_leader() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
    let open = if snapshot {
        DataService::from_raft_node
    } else {
        DataService::from_replicated_log
    };
    let service = open(
        DataServiceConfig::default(),
        node.clone(),
        HashMap::new(),
        Arc::new(MemoryStore::new()),
        Arc::new(SystemClock::new()),
    )
    .unwrap();
    (node, service)
}

#[test]
fn parked_write_submitted_before_unwind_remains_writable() {
    let (node, service) = raft_service(true);
    let id = service
        .create_or_open_internal(CreateOrOpenReq::named(
            ObjectKind::Counter,
            "drop",
            "counter",
        ))
        .unwrap()
        .object_id;
    let entry = service.lookup_object_unchecked(id).unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _pending = enqueue_add(&service, &entry);
        panic!("writer unwound after enqueue");
    }));
    assert!(result.is_err());
    entry.pending_applies.wait_empty(&service).unwrap();
    assert!(service.apply_queues.queues().is_empty());
    let mut request = BinWriter::new();
    request.write_u64(id);
    request.write_i64(1);
    let mut response = BinWriter::new();
    service
        .dispatch_frame(
            Opcode::CounterAdd,
            FLAG_DURABLE,
            1,
            request.into_vec(),
            &mut response,
        )
        .0
        .unwrap();
    assert_eq!(BinReader::new(response.as_slice()).read_i64().unwrap(), 2);
    // Final shutdown can also meet a committed reservation before its writer starts to wait.
    let before = node.applied_index();
    let pending = enqueue_add(&service, &entry);
    let PipelinedEnqueue::Pending { sync_tok, .. } = &pending else {
        unreachable!()
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    while node.applied_index() <= before {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(
        node.query_state(move |sm| {
            let e = sm.service().lookup_object_unchecked(id).unwrap();
            let PrimitiveBody::Counter(counter) = &e.body else {
                unreachable!()
            };
            counter.get()
        })
        .unwrap(),
        3
    );
    assert!(service.log.is_unresolved(*sync_tok));
    // A session close can already have removed the entry from the catalog.
    service.catalog.write().unwrap().by_id.remove(&id);
    service.signal_shutdown();
    service.discard_final_applies();
    assert!(!service.log.is_unresolved(*sync_tok));
    let err = service
        .finish_pipelined_commit(&entry, pending)
        .unwrap_err();
    assert_eq!(err.status_code(), crate::error::StatusCode::Timeout);
    node.shutdown();
}

#[test]
fn parked_write_shutdown_releases_a_sleeping_gate_waiter() {
    let service = Arc::new(DataService::in_memory());
    let id = service
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "stop", "gate"))
        .unwrap()
        .object_id;
    let entry = service.lookup_object_unchecked(id).unwrap();
    let key = entry
        .pending_applies
        .enqueue(0, 0, Box::new(|| ()))
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = {
        let service = service.clone();
        let entry = entry.clone();
        std::thread::spawn(move || {
            let result = {
                let _gate = service.durable_gate(&entry).unwrap();
                entry.pending_applies.wait_empty(&service)
            };
            tx.send(result).unwrap();
        })
    };
    let until = Instant::now() + Duration::from_secs(3);
    while entry.pending_applies.inner.lock().unwrap().waiters == 0 {
        assert!(Instant::now() < until);
        std::thread::yield_now();
    }
    service.signal_shutdown();
    let result = rx.recv_timeout(Duration::from_secs(1));
    // Release the worker even if it missed the shutdown wake.
    assert_eq!(entry.pending_applies.pending_count(), 1);
    entry.pending_applies.mark_and_drain_nonblocking(key, false);
    worker.join().unwrap();
    assert!(matches!(result, Ok(Err(DataError::Timeout(_)))));
    assert!(entry.durable_gate.try_lock().is_ok());
}

#[test]
fn parked_write_graceful_shutdown_delivers_admitted_receipts_in_order() {
    let service = DataService::in_memory();
    let id = service
        .create_or_open_internal(CreateOrOpenReq::named(
            ObjectKind::Counter,
            "stop",
            "admitted",
        ))
        .unwrap()
        .object_id;
    let entry = service.lookup_object_unchecked(id).unwrap();
    let queue = &entry.pending_applies;
    let first = queue.enqueue(0, 0, Box::new(|| ())).unwrap();
    let applied = Arc::new(AtomicBool::new(false));
    let second = {
        let applied = applied.clone();
        queue
            .enqueue(
                0,
                0,
                Box::new(move || applied.store(true, Ordering::Release)),
            )
            .unwrap()
    };
    service.signal_shutdown();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = {
        let queue = queue.clone();
        std::thread::spawn(move || {
            queue.finish_and_drain(second, true);
            tx.send(applied.load(Ordering::Acquire)).unwrap();
        })
    };
    let until = Instant::now() + Duration::from_secs(2);
    while queue.inner.lock().unwrap().waiters == 0 && !worker.is_finished() {
        assert!(Instant::now() < until);
        std::thread::yield_now();
    }
    queue.finish_and_drain(first, true);
    assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap());
    worker.join().unwrap();
}

fn enqueue_add<'a>(
    service: &'a DataService,
    entry: &'a Arc<ObjectEntry>,
) -> PipelinedEnqueue<'a, i64> {
    let mut r = BinWriter::new();
    r.write_u8(WAL_CMD_COUNTER_ADD);
    r.write_u64(entry.meta.object_id);
    r.write_i64(1);
    let target = entry.clone();
    service
        .enqueue_pipelined_under_gate(
            entry,
            service.durable_gate(entry).unwrap(),
            PipelinedWalPayload {
                prefix: &[],
                payload: r.as_slice(),
            },
            move || {
                let PrimitiveBody::Counter(c) = &target.body else {
                    unreachable!()
                };
                c.add(1).unwrap()
            },
        )
        .unwrap()
}

fn open_fenced_session(service: &DataService) -> u64 {
    let mut req = BinWriter::new();
    req.write_u64(60_000);
    req.write_u32(1);
    req.write_u64(1);
    req.write_u64(1);
    let mut out = BinWriter::new();
    service
        .handle_session_open_fenced(req.as_slice(), &mut out)
        .unwrap();
    BinReader::new(out.as_slice()).read_u64().unwrap()
}

fn local_close_with_a_delayed_receipt(expiry: bool) {
    let dir = super::tests::fresh_dir("pending-close");
    let clock = Arc::new(crate::ManualClock::new(1000));
    let open = || {
        DataService::open(
            DataServiceConfig::default(),
            Arc::new(
                LocalWalDataLog::open(&dir.0, crate::DurabilityMode::WalFdatasyncGroupCommit)
                    .unwrap(),
            ),
            Arc::new(MemoryStore::new()),
            clock.clone(),
        )
        .unwrap()
    };
    let service = open();
    let sid = if expiry {
        open_fenced_session(&service)
    } else {
        let mut req = BinWriter::new();
        req.write_u64(60_000);
        req.write_str("close");
        let mut out = BinWriter::new();
        service
            .handle_open_session(req.as_slice(), &mut out)
            .unwrap();
        BinReader::new(out.as_slice()).read_u64().unwrap()
    };
    let mut object = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "close", sid);
    object.durable_default = true;
    let id = service.create_or_open_internal(object).unwrap().object_id;
    let entry = service.lookup_object_unchecked(id).unwrap();
    let pending = enqueue_add(&service, &entry);
    if expiry {
        clock.advance_ms(60_001);
        service.tick_reaper();
    } else {
        assert!(matches!(
            service.close_session(sid),
            Err(DataError::Timeout(_))
        ));
    }
    assert!(service.lookup_object_unchecked(id).is_ok());
    assert!(
        service
            .sessions
            .lock()
            .unwrap()
            .get(sid)
            .unwrap()
            .ephemeral_objects
            .contains(&id)
    );
    assert_eq!(service.finish_pipelined_commit(&entry, pending).unwrap(), 1);
    if expiry {
        service.tick_reaper();
    } else {
        assert_eq!(service.close_session(sid).unwrap(), 1);
    }
    assert!(!service.sessions.lock().unwrap().contains(sid));
    assert!(service.lookup_object_unchecked(id).is_err());
    drop(entry);
    drop(service);
    let recovered = open();
    assert!(recovered.lookup_object_unchecked(id).is_err());
    assert!(!recovered.sessions.lock().unwrap().contains(sid));
}

#[test]
fn local_session_close_retries_after_a_gate_timeout() {
    local_close_with_a_delayed_receipt(false);
}

#[test]
fn local_session_expiry_retries_after_a_gate_timeout() {
    local_close_with_a_delayed_receipt(true);
}

#[test]
fn an_apply_panic_fences_the_entry_and_wakes_its_reader() {
    for snapshot in [false, true] {
        let (node, service) = raft_service(snapshot);
        let id = service
            .create_or_open_internal(CreateOrOpenReq::named(
                ObjectKind::Counter,
                "apply",
                "damaged",
            ))
            .unwrap()
            .object_id;
        let entry = service.lookup_object_unchecked(id).unwrap();
        let mut record = BinWriter::new();
        record.write_u8(WAL_CMD_COUNTER_ADD);
        record.write_u64(id);
        record.write_i64(1);
        let before = node.applied_index();
        let pending = service
            .enqueue_pipelined_under_gate(
                &entry,
                service.durable_gate(&entry).unwrap(),
                PipelinedWalPayload {
                    prefix: &[],
                    payload: record.as_slice(),
                },
                || panic!("injected apply fault"),
            )
            .unwrap();
        drop(enqueue_add(&service, &entry));
        let deadline = Instant::now() + Duration::from_secs(3);
        while node.applied_index() < before + 2 {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(service.apply_queues.queues().len(), 1);
        let (send, recv) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                send.send(
                    entry
                        .pending_applies
                        .wait_in_flight(Some(service.log.as_ref())),
                )
                .unwrap()
            });
            let deadline = Instant::now() + Duration::from_secs(3);
            while entry.pending_applies.inner.lock().unwrap().waiters == 0 {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            let write = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                service.finish_pipelined_commit(&entry, pending)
            }));
            let read = recv.recv_timeout(Duration::from_secs(1));
            // Release even a reader that missed the wake under test.
            if read.is_err() {
                entry.pending_applies.stop_waits();
            }
            assert!(matches!(write, Ok(Err(DataError::Timeout(_)))));
            assert!(matches!(read, Ok(Err(DataError::Timeout(_)))));
        });
        entry.pending_applies.settle(&service).unwrap();
        assert_eq!(entry.pending_applies.pending_count(), 0);
        assert!(service.apply_queues.queues().is_empty());
        let read = || {
            let mut out = BinWriter::new();
            service
                .dispatch_frame(
                    Opcode::CounterGet,
                    0,
                    1,
                    id.to_le_bytes().to_vec(),
                    &mut out,
                )
                .0?;
            BinReader::new(out.as_slice()).read_i64()
        };
        let write = || {
            service
                .dispatch_frame(
                    Opcode::CounterAdd,
                    FLAG_DURABLE,
                    1,
                    record.as_slice()[1..].to_vec(),
                    &mut BinWriter::new(),
                )
                .0
        };
        assert!(matches!(read(), Err(DataError::Timeout(_))));
        assert!(matches!(write(), Err(DataError::Timeout(_))));
        service.recover_leadership().unwrap();
        if snapshot {
            assert_eq!(read().unwrap(), 2);
            write().unwrap();
            assert_eq!(read().unwrap(), 3);
        } else {
            assert!(matches!(read(), Err(DataError::Timeout(_))));
            assert!(matches!(write(), Err(DataError::Timeout(_))));
        }
        let other = service
            .create_or_open_internal(CreateOrOpenReq::named(
                ObjectKind::Counter,
                "apply",
                "healthy",
            ))
            .unwrap()
            .object_id;
        let healthy = service.lookup_object_unchecked(other).unwrap();
        assert_eq!(
            service
                .finish_pipelined_commit(&healthy, enqueue_add(&service, &healthy))
                .unwrap(),
            1
        );
        node.shutdown();
    }
}

#[test]
fn an_abandoned_local_burst_finishes_its_submitted_adds() {
    let dir = super::tests::fresh_dir("burst-unwind");
    let log = Arc::new(
        LocalWalDataLog::open(&dir.0, crate::DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    );
    let service = DataService::open(
        DataServiceConfig::default(),
        log,
        Arc::new(MemoryStore::new()),
        Arc::new(SystemClock::new()),
    )
    .unwrap();
    let id = service
        .create_or_open_internal(CreateOrOpenReq::named(
            ObjectKind::Counter,
            "burst",
            "counter",
        ))
        .unwrap()
        .object_id;
    let entry = service.lookup_object_unchecked(id).unwrap();
    let outputs = Arc::new(Mutex::new(vec![None; 2]));
    let mut staged = false;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut drains = Vec::new();
        let items = [1, 2]
            .into_iter()
            .enumerate()
            .map(|(slot_idx, delta)| PreparedBurstItem {
                slot_idx,
                entry: entry.clone(),
                action: BurstOpAction::CounterAdd { delta },
            })
            .collect();
        service.enqueue_same_object_burst_run(items, &outputs, &mut drains, &mut 0);
        staged = drains.len() == 1 && entry.pending_applies.pending_count() == 1;
        panic!("burst abandoned before the shared sync");
    }));
    assert!(result.is_err() && staged);
    assert_eq!(entry.pending_applies.pending_count(), 0);
    let PrimitiveBody::Counter(c) = &entry.body else {
        unreachable!()
    };
    assert_eq!(c.get(), 3);
    assert_eq!(
        service
            .finish_pipelined_commit(&entry, enqueue_add(&service, &entry))
            .unwrap(),
        4
    );
}

#[test]
fn partial_local_session_close_can_finish_after_wal_repair_and_restart() {
    let dir = super::tests::fresh_dir("partial-close");
    let open = || {
        let log = Arc::new(
            LocalWalDataLog::open(&dir.0, crate::DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
        );
        let service = DataService::open(
            DataServiceConfig::default(),
            log.clone(),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap();
        (log, service)
    };
    let (log, service) = open();
    let id = open_fenced_session(&service);
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "partial", id);
    req.durable_default = true;
    for _ in 0..2 {
        service.create_or_open_internal(req.clone()).unwrap();
    }
    let ids = service
        .sessions
        .lock()
        .unwrap()
        .get(id)
        .unwrap()
        .ephemeral_objects
        .iter()
        .copied()
        .collect::<Vec<_>>();
    let last = service.lookup_object_unchecked(ids[1]).unwrap();
    let gate = service.durable_gate(&last).unwrap();
    let failed = std::thread::scope(|scope| {
        let close = scope.spawn(|| service.close_session(id));
        let deadline = Instant::now() + Duration::from_secs(3);
        while service.lookup_object_unchecked(ids[0]).is_ok() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        log.fail_next_syncs(1);
        drop(gate);
        close.join().unwrap()
    });
    assert!(matches!(failed, Err(DataError::Timeout(_))), "{failed:?}");
    drop(last);
    drop(service);
    drop(log);
    let (_log, service) = open();
    assert!(service.lookup_object_unchecked(ids[0]).is_err());
    assert!(service.lookup_object_unchecked(ids[1]).is_ok());
    assert_eq!(service.close_session(id).unwrap(), 1);
}
