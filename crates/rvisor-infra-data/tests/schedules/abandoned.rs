//! Exercise unwinding in the interval after real submission and before the waiter starts.
use super::*;
use rvisor_infra_log::raft::{ClusterConfig, RaftConfig, WalDurability};

fn raft_service() -> (Arc<RaftNode<DataRaftStateMachine>>, DataService) {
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
    (node, service)
}

#[test]
fn parked_write_submitted_before_unwind_remains_writable() {
    let (node, service) = raft_service();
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
        ordinary_session(&service)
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

#[cfg(unix)]
#[test]
fn durable_apply_panic_aborts_and_reopens_from_the_wal() {
    use std::io::Read;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Child, Command, Stdio};

    const WAL_DIR: &str = "RVISOR_TEST_DURABLE_APPLY_PANIC_DIR";
    const REPLAY: &str = "RVISOR_TEST_DURABLE_APPLY_PANIC_REPLAY";
    if let Some(dir) = std::env::var_os(WAL_DIR) {
        if std::env::var_os(REPLAY).is_some() {
            struct PanicClock;
            impl Clock for PanicClock {
                fn now_ms(&self) -> u64 {
                    panic!("injected clock fault during queue replay")
                }
            }
            let log = LocalWalDataLog::open(&dir, crate::DurabilityMode::WalFdatasyncGroupCommit)
                .unwrap();
            let _ = DataService::open(
                DataServiceConfig::default(),
                Arc::new(log),
                Arc::new(MemoryStore::new()),
                Arc::new(PanicClock),
            );
        } else {
            let (_, service) = group_commit_service(dir.as_ref());
            let id = service
                .create_or_open_internal(CreateOrOpenReq::named(
                    ObjectKind::Counter,
                    "apply",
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
            let _ = service.commit_ordered_durable(&entry, record.as_slice(), move || {
                let PrimitiveBody::Counter(counter) = &target.body else {
                    unreachable!()
                };
                counter.add(37).unwrap();
                panic!("injected fault after mutating the counter");
            });
        }
        panic!("durable apply returned to caller");
    }

    struct Reap(Child);
    impl Drop for Reap {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let dir = super::tests::fresh_dir("apply-panic");
    let check_abort = |replay: bool, id: u64| {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "service::abandoned::durable_apply_panic_aborts_and_reopens_from_the_wal",
            "--nocapture",
        ])
        .current_dir(&dir.0)
        .env(WAL_DIR, &dir.0)
        .env_remove(REPLAY)
        .env("RUST_BACKTRACE", "0")
        .stderr(Stdio::piped())
        .stdout(Stdio::null());
        if replay {
            cmd.env(REPLAY, "1");
        }
        let mut child = Reap(cmd.spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "durable apply child did not exit"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        let mut stderr = String::new();
        child
            .0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert_eq!(status.signal(), Some(6), "{status}: {stderr}"); // SIGABRT
        assert!(
            stderr
                .lines()
                .any(|line| line.starts_with(&format!("durable apply panicked for object {id}"))),
            "{stderr}"
        );
    };
    check_abort(false, 1);
    let (log, recovered) = group_commit_service(&dir.0);
    let mut out = BinWriter::new();
    recovered
        .dispatch_frame(
            Opcode::CounterGet,
            0,
            1,
            1u64.to_le_bytes().to_vec(),
            &mut out,
        )
        .0
        .unwrap();
    assert_eq!(BinReader::new(out.as_slice()).read_i64().unwrap(), 1);

    let queue = recovered
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Queue, "apply", "queue"))
        .unwrap()
        .object_id;
    let mut put = BinWriter::new();
    put.write_u8(WAL_CMD_QUEUE_PUT_V2);
    put.write_u64(queue);
    put.write_u64(0);
    put.write_u64(0);
    put.write_u32(0);
    log.append(put.as_slice()).unwrap();
    drop((recovered, log));
    check_abort(true, queue);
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
        let items = [1_i64, 2]
            .into_iter()
            .enumerate()
            .map(|(slot_idx, delta)| PreparedBurstItem {
                slot_idx,
                entry: entry.clone(),
                action: BurstOpAction::CounterAdd {
                    delta,
                    payload: [id.to_le_bytes(), delta.to_le_bytes()].concat(),
                },
            })
            .collect();
        service.enqueue_same_object_burst_run(items, &outputs, &mut drains, &mut 0, &mut |_, _| {
            unreachable!("counter has headroom")
        });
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

fn group_commit_service(path: &std::path::Path) -> (Arc<LocalWalDataLog>, DataService) {
    let log = Arc::new(
        LocalWalDataLog::open(path, crate::DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    );
    let service = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(crate::ManualClock::new(1000)),
    )
    .unwrap();
    (log, service)
}

fn ordinary_session(service: &DataService) -> u64 {
    let mut req = BinWriter::new();
    req.write_u64(60_000);
    req.write_str("close");
    let mut out = BinWriter::new();
    service
        .handle_open_session(req.as_slice(), &mut out)
        .unwrap();
    BinReader::new(out.as_slice()).read_u64().unwrap()
}

fn attached_counter(service: &DataService, sid: u64) -> u64 {
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "close", sid);
    req.durable_default = true;
    service.create_or_open_internal(req).unwrap().object_id
}

fn delete_count(log: &LocalWalDataLog, id: u64) -> usize {
    let mut delete = BinWriter::new();
    delete.write_u8(WAL_CMD_DELETE_OBJECT);
    delete.write_u64(id);
    log.replay_from(1)
        .unwrap()
        .iter()
        .filter(|e| e.payload == delete.as_slice())
        .count()
}

fn restart_before_close_retry(fenced: bool, fail_sync: bool) {
    use crate::{DataClient, DataServer, ListenEndpoint};
    let dir = super::tests::fresh_dir("restart-before-retry");
    let (log, service) = group_commit_service(&dir.0);
    let sid = if fenced {
        open_fenced_session(&service)
    } else {
        ordinary_session(&service)
    };
    let id = attached_counter(&service, sid);
    let unbound = attached_counter(&service, 0);
    let entry = service.lookup_object_unchecked(id).unwrap();
    let add = enqueue_add(&service, &entry);
    if fail_sync {
        assert_eq!(service.finish_pipelined_commit(&entry, add).unwrap(), 1);
        log.fail_next_syncs(1);
        assert!(matches!(service.close_session(sid), Err(DataError::Io(_))));
    } else {
        assert!(matches!(
            service.close_session(sid),
            Err(DataError::Timeout(_))
        ));
        assert_eq!(service.finish_pipelined_commit(&entry, add).unwrap(), 1);
    }
    drop((entry, service, log));
    if !fenced && fail_sync {
        let log = Arc::new(
            LocalWalDataLog::open(&dir.0, crate::DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
        );
        log.fail_next_syncs(1);
        let opening = DataService::open(
            DataServiceConfig::default(),
            log,
            Arc::new(MemoryStore::new()),
            Arc::new(crate::ManualClock::new(1000)),
        );
        assert!(
            matches!(opening, Err(DataError::Io(_))),
            "served before the recovery DELETE synced"
        );
    }
    for restart in 1..=2 {
        let (log, service) = group_commit_service(&dir.0);
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::new(service))
            .unwrap()
            .with_reaper(false)
            .spawn();
        let mut client = DataClient::connect_str(&server.bound_addr().to_string()).unwrap();
        let timeout = Some(Duration::from_secs(5));
        client.set_timeouts(timeout, timeout).unwrap();
        let read = client.counter_get(id, false);
        if fenced && restart == 1 {
            assert_eq!(read.unwrap(), 1);
            assert_eq!(delete_count(&log, id), 0);
            assert_eq!(server.service().close_session(sid).unwrap(), 1);
        } else {
            assert!(
                matches!(read, Err(DataError::NotFound(_))),
                "recovered read: {read:?}"
            );
            assert_eq!(server.service().close_session(sid).unwrap(), 0);
        }
        assert_eq!(delete_count(&log, id), 1);
        assert_eq!(client.counter_get(unbound, false).unwrap(), 0);
        assert_eq!(delete_count(&log, unbound), 0);
        drop(client);
        server.shutdown();
    }
}

#[test]
fn ordinary_session_ends_on_restart_after_gate_timeout() {
    restart_before_close_retry(false, false);
}
#[test]
fn ordinary_session_ends_on_restart_after_delete_sync_failure() {
    restart_before_close_retry(false, true);
}
#[test]
fn fenced_session_survives_restart_after_gate_timeout() {
    restart_before_close_retry(true, false);
}
#[test]
fn fenced_session_survives_restart_after_delete_sync_failure() {
    restart_before_close_retry(true, true);
}

#[test]
fn reused_session_number_only_owns_the_counter_created_after_its_open() {
    let dir = super::tests::fresh_dir("reused-session");
    let (sid, orphan) = {
        let (_log, service) = group_commit_service(&dir.0);
        let sid = ordinary_session(&service);
        (sid, attached_counter(&service, sid))
    };
    let owned = {
        let log =
            LocalWalDataLog::open(&dir.0, crate::DurabilityMode::WalFdatasyncGroupCommit).unwrap();
        // Model the second boot of an older service, which replayed CREATE without a sweep.
        // Append its real OPEN and CREATE payloads to the same on-disk WAL.
        let producer = DataService::in_memory();
        for record in log.replay_from(1).unwrap() {
            producer.apply_wal_command(&record.payload, None).unwrap();
        }
        assert_eq!(open_fenced_session(&producer), sid);
        let owned = attached_counter(&producer, sid);
        for record in producer.log().replay_from(1).unwrap() {
            log.append(&record.payload).unwrap();
        }
        owned
    };
    let after_close = {
        let (log, service) = group_commit_service(&dir.0);
        let sessions = service.sessions.lock().unwrap();
        let attachments = &sessions.get(sid).unwrap().ephemeral_objects;
        assert_eq!(attachments.iter().copied().collect::<Vec<_>>(), [owned]);
        drop(sessions);
        assert!(matches!(
            service.lookup_object_unchecked(orphan),
            Err(DataError::NotFound(_))
        ));
        assert!(service.lookup_object_unchecked(owned).is_ok());
        assert_eq!(
            (delete_count(&log, orphan), delete_count(&log, owned)),
            (1, 0)
        );
        assert_eq!(service.close_session(sid).unwrap(), 1);
        assert!(matches!(
            service.lookup_object_unchecked(owned),
            Err(DataError::NotFound(_))
        ));
        assert_eq!(
            (delete_count(&log, orphan), delete_count(&log, owned)),
            (1, 1)
        );
        log.last_index()
    };
    let (log, service) = group_commit_service(&dir.0);
    assert!(!service.sessions.lock().unwrap().contains(sid));
    for id in [orphan, owned] {
        assert!(matches!(
            service.lookup_object_unchecked(id),
            Err(DataError::NotFound(_))
        ));
        assert_eq!(delete_count(&log, id), 1);
    }
    assert_eq!(log.last_index(), after_close);
}

/// A fenced producer commits OPEN first, so this CREATE represents an ordinary session's object
/// followed by reuse of its session number.
#[test]
fn recovery_deletes_an_object_created_before_the_fenced_open() {
    let dir = super::tests::fresh_dir("late-open");
    {
        let (log, service) = group_commit_service(&dir.0);
        let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "close", 44);
        req.durable_default = true;
        req.home_region = DataServiceConfig::default().region_name;
        let mut create = BinWriter::new();
        encode_wal_create_object(&mut create, 77, &req, 0, 0, None);
        log.append(create.as_slice()).unwrap();
        service.sessions.lock().unwrap().raise_next_session_id(44);
        assert_eq!(open_fenced_session(&service), 44);
    }
    let (log, service) = group_commit_service(&dir.0);
    assert!(matches!(
        service.lookup_object_unchecked(77),
        Err(DataError::NotFound(_))
    ));
    assert_eq!(delete_count(&log, 77), 1);
    assert_eq!(service.close_session(44).unwrap(), 0);
}

#[test]
fn simultaneous_local_closes_count_each_object_once() {
    let dir = super::tests::fresh_dir("two-closes");
    let (log, service) = group_commit_service(&dir.0);
    let service = Arc::new(service);
    let sid = ordinary_session(&service);
    let a = attached_counter(&service, sid);
    let entry = service.lookup_object_unchecked(a).unwrap();
    let gate = service.durable_gate(&entry).unwrap();
    let initial = Arc::strong_count(&entry);
    let wait_for_closers = |n| {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Arc::strong_count(&entry) < initial + n && Instant::now() < deadline {
            std::thread::yield_now();
        }
        Arc::strong_count(&entry) >= initial + n
    };
    let start_close = || {
        let service = service.clone();
        std::thread::spawn(move || service.close_session(sid))
    };
    let first = start_close();
    assert!(wait_for_closers(1));
    let b = attached_counter(&service, sid);
    let second = start_close();
    assert!(wait_for_closers(2));
    drop(gate);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !first.is_finished() || !second.is_finished() {
        assert!(Instant::now() < deadline, "close did not finish");
        std::thread::yield_now();
    }
    assert_eq!(
        first.join().unwrap().unwrap() + second.join().unwrap().unwrap(),
        2
    );
    drop((entry, service, log));
    let (log, service) = group_commit_service(&dir.0);
    assert!(!service.sessions.lock().unwrap().contains(sid));
    for id in [a, b] {
        assert!(matches!(
            service.lookup_object_unchecked(id),
            Err(DataError::NotFound(_))
        ));
        assert_eq!(delete_count(&log, id), 1);
    }
}
