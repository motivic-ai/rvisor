//! Exercise unwinding in the interval after real submission and before the waiter starts.
use super::*;
use rvisor_infra_log::raft::{ClusterConfig, RaftConfig, WalDurability};

#[test]
fn parked_write_submitted_before_unwind_remains_writable() {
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
    let service = DataService::from_raft_node(
        DataServiceConfig::default(),
        node.clone(),
        HashMap::new(),
        Arc::new(MemoryStore::new()),
        Arc::new(SystemClock::new()),
    )
    .unwrap();
    let id = service
        .create_or_open_internal(CreateOrOpenReq::named(
            ObjectKind::Counter,
            "drop",
            "counter",
        ))
        .unwrap()
        .object_id;
    let entry = service.lookup_object_unchecked(id).unwrap();
    let mut record = BinWriter::new();
    record.write_u8(WAL_CMD_COUNTER_ADD);
    record.write_u64(id);
    record.write_i64(1);
    let target = entry.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _pending = service
            .enqueue_pipelined_under_gate(
                &entry,
                service.durable_gate(&entry).unwrap(),
                PipelinedWalPayload {
                    prefix: &[],
                    payload: record.as_slice(),
                },
                move || {
                    let PrimitiveBody::Counter(counter) = &target.body else {
                        unreachable!()
                    };
                    counter.add(1).unwrap()
                },
            )
            .unwrap();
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
    // Final shutdown can also meet a submitted reservation before its writer starts to wait.
    let pending = service
        .enqueue_pipelined_under_gate(
            &entry,
            service.durable_gate(&entry).unwrap(),
            PipelinedWalPayload {
                prefix: &[],
                payload: record.as_slice(),
            },
            || (),
        )
        .unwrap();
    let PipelinedEnqueue::Pending { sync_tok, .. } = &pending else {
        unreachable!()
    };
    assert!(service.log.is_unresolved(*sync_tok));
    // A session close can already have removed the entry from the catalog.
    service.catalog.write().unwrap().by_id.remove(&id);
    service.signal_shutdown();
    service.discard_final_applies();
    assert!(!service.log.is_unresolved(*sync_tok));
    drop(pending);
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
