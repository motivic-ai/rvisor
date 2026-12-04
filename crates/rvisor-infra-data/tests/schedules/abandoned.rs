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
        .finish_pipelined_commit(&mut RequestCtx::default(), &entry, pending)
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
                let _gate = service
                    .durable_gate(&RequestCtx::default(), &entry)
                    .unwrap();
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
    let mut ctx = RequestCtx::default();
    let gate = service.durable_gate(&ctx, entry).unwrap();
    service
        .enqueue_pipelined_under_gate(
            &mut ctx,
            entry,
            gate,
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
    req.write_u64(1);
    let mut out = BinWriter::new();
    service
        .handle_session_open_fenced(&mut RequestCtx::default(), req.as_slice(), &mut out)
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
                LocalWalDataLog::open(dir.path(), crate::DurabilityMode::WalFdatasyncGroupCommit)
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
            service.close_session(&mut RequestCtx::default(), sid),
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
    assert_eq!(
        service
            .finish_pipelined_commit(&mut RequestCtx::default(), &entry, pending)
            .unwrap(),
        1
    );
    if expiry {
        service.tick_reaper();
    } else {
        assert_eq!(
            service
                .close_session(&mut RequestCtx::default(), sid)
                .unwrap(),
            1
        );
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
                fn now_unix_ms(&self) -> u64 {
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
            let _ = service.commit_ordered_durable(
                &mut RequestCtx::default(),
                &entry,
                record.as_slice(),
                move || {
                    let PrimitiveBody::Counter(counter) = &target.body else {
                        unreachable!()
                    };
                    counter.add(37).unwrap();
                    panic!("injected fault after mutating the counter");
                },
            );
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
        .current_dir(dir.path())
        .env(WAL_DIR, dir.path())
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
    let (log, recovered) = group_commit_service(dir.path());
    recovered.start_serving().unwrap();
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
        LocalWalDataLog::open(dir.path(), crate::DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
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
        service.enqueue_same_object_burst_run(
            &mut RequestCtx::default(),
            items,
            &outputs,
            &mut drains,
            &mut 0,
            &mut |_, _| unreachable!("counter has headroom"),
        );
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
            .finish_pipelined_commit(
                &mut RequestCtx::default(),
                &entry,
                enqueue_add(&service, &entry),
            )
            .unwrap(),
        4
    );
}

#[test]
fn partial_local_session_close_can_finish_after_wal_repair_and_restart() {
    let dir = super::tests::fresh_dir("partial-close");
    let open = || {
        let log = Arc::new(
            LocalWalDataLog::open(dir.path(), crate::DurabilityMode::WalFdatasyncGroupCommit)
                .unwrap(),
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
    let gate = service.durable_gate(&RequestCtx::default(), &last).unwrap();
    let failed = std::thread::scope(|scope| {
        let close = scope.spawn(|| service.close_session(&mut RequestCtx::default(), id));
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
    assert_eq!(
        service
            .close_session(&mut RequestCtx::default(), id)
            .unwrap(),
        1
    );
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
        .handle_open_session(&mut RequestCtx::default(), req.as_slice(), &mut out)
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
    let (log, service) = group_commit_service(dir.path());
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
        assert_eq!(
            service
                .finish_pipelined_commit(&mut RequestCtx::default(), &entry, add)
                .unwrap(),
            1
        );
        log.fail_next_syncs(1);
        assert!(matches!(
            service.close_session(&mut RequestCtx::default(), sid),
            Err(DataError::Io(_))
        ));
    } else {
        assert!(matches!(
            service.close_session(&mut RequestCtx::default(), sid),
            Err(DataError::Timeout(_))
        ));
        assert_eq!(
            service
                .finish_pipelined_commit(&mut RequestCtx::default(), &entry, add)
                .unwrap(),
            1
        );
    }
    drop((entry, service, log));
    if !fenced && fail_sync {
        let (log, service) = group_commit_service(dir.path());
        log.fail_next_syncs(1);
        let service = Arc::new(service);
        let endpoint = || ListenEndpoint::Tcp("127.0.0.1:0".into());
        let binding = DataServer::bind(endpoint(), service.clone());
        assert!(
            matches!(binding, Err(DataError::Io(_))),
            "served before the recovery DELETE synced"
        );
        // This WAL refuses further appends until reopen. A second frontend must also fail.
        let rpc = crate::DataRpcHandler::new(service)
            .and_then(|handler| crate::DataRpcServer::start(endpoint(), handler, 1));
        assert!(matches!(rpc, Err(DataError::Io(_))));
    }
    for restart in 1..=2 {
        let (log, service) = group_commit_service(dir.path());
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
            assert_eq!(
                server
                    .service()
                    .close_session(&mut RequestCtx::default(), sid)
                    .unwrap(),
                1
            );
        } else {
            assert!(
                matches!(read, Err(DataError::NotFound(_))),
                "recovered read: {read:?}"
            );
            assert_eq!(
                server
                    .service()
                    .close_session(&mut RequestCtx::default(), sid)
                    .unwrap(),
                0
            );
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
fn retried_close_and_heartbeat_after_restart_do_not_act_on_new_session() {
    let dir = super::tests::fresh_dir("session-id-floor-retry");
    let (s1, c1) = {
        let (log, service) = group_commit_service(dir.path());
        let s1 = ordinary_session(&service);
        assert_eq!(s1, 1);
        let c1 = attached_counter(&service, s1);
        log.fail_next_syncs(1);
        assert!(matches!(
            service.close_session(&mut RequestCtx::default(), s1),
            Err(DataError::Io(_))
        ));
        (s1, c1)
    };

    let (_log, service) = group_commit_service(dir.path());
    let (server, mut client) = serve_without_reaper(service);
    // Recovery deleted the unattached ordinary session's counter.
    assert!(matches!(
        client.counter_get(c1, false),
        Err(DataError::NotFound(_))
    ));

    // Intervening fenced session open after restart must NOT reuse s1.
    let (s2, _) = client
        .session_open_fenced(60_000, JobId::new(1, 1), 1, 1)
        .unwrap();
    assert_ne!(s2, s1, "session ID repeated across restart");
    assert!(s2 > s1, "post-restart session ID {s2} must exceed {s1}");
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "close", s2);
    req.durable_default = true;
    let c2 = client.create_or_open(&req).unwrap().object_id;
    assert_eq!(client.counter_add(c2, 42, true).unwrap(), 42);

    // Retried close and heartbeat from the pre-restart client holding s1 must not touch s2.
    assert_eq!(client.close_session(s1).unwrap(), 0);
    assert!(matches!(
        client.heartbeat_session(s1, 60_000),
        Err(DataError::NotFound(_))
    ));
    assert_eq!(client.counter_get(c2, false).unwrap(), 42);
    assert!(client.heartbeat_session(s2, 60_000).is_ok());

    drop(client);
    server.shutdown();
}

#[test]
fn ordinary_session_owning_nothing_durable_never_repeats_id_across_restarts() {
    let dir = super::tests::fresh_dir("ordinary-empty-restart");
    let s1 = {
        let (_log, service) = group_commit_service(dir.path());
        let s1 = ordinary_session(&service);
        assert_eq!(s1, 1);
        s1
    };

    let (s2, s3) = {
        let (log, service) = group_commit_service(dir.path());
        let s2 = ordinary_session(&service);
        assert!(s2 > s1, "boot 2 session ID {s2} must exceed boot 1 {s1}");
        let idx_after_s2 = log.last_index();
        let s3 = ordinary_session(&service);
        assert_eq!(s3, s2 + 1);
        // Subsequent ordinary opens within the reserved block write no extra WAL record.
        assert_eq!(log.last_index(), idx_after_s2);
        (s2, s3)
    };

    let (_log, service) = group_commit_service(dir.path());
    let s4 = ordinary_session(&service);
    assert!(s4 > s3 && s4 > s2 && s4 > s1);
}

#[test]
fn snapshot_carries_session_id_floor_across_compaction() {
    let dir = super::tests::fresh_dir("snapshot-session-floor");
    let (snapshot, s3) = {
        let (log, service) = group_commit_service(dir.path());
        let s1 = ordinary_session(&service);
        let s2 = ordinary_session(&service);
        assert_eq!((s1, s2), (1, 2));
        assert_eq!(
            service
                .close_session(&mut RequestCtx::default(), s1)
                .unwrap(),
            0
        );
        assert_eq!(
            service
                .close_session(&mut RequestCtx::default(), s2)
                .unwrap(),
            0
        );
        let snap = service
            .encode_snapshot(log.last_index(), log.leader_term())
            .unwrap();
        log.compact_up_to(log.last_index()).unwrap();
        // Fast-path ordinary open after snapshot + compaction writes no WAL record; the snapshot's
        // next_session_id must carry the reserved ceiling so a crash/restart never reuses s3.
        let s3 = ordinary_session(&service);
        assert_eq!(s3, 3);
        (snap, s3)
    };

    let (_log, service) = group_commit_service(dir.path());
    service.restore_snapshot(&snapshot).unwrap();
    service.sync_from_log().unwrap();
    let s_after = ordinary_session(&service);
    assert!(
        s_after > s3,
        "post-snapshot session ID {s_after} must exceed pre-snapshot {s3}"
    );
    let s_fenced = open_fenced_session(&service);
    assert!(s_fenced > s_after);
}

pub(super) fn serve_without_reaper(
    service: DataService,
) -> (crate::DataServerHandle, crate::DataClient) {
    let server = crate::DataServer::bind(
        crate::ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::new(service),
    )
    .unwrap()
    .with_reaper(false)
    .spawn();
    let client = crate::DataClient::connect(server.bound_addr()).unwrap();
    let timeout = Some(Duration::from_secs(8));
    client.set_timeouts(timeout, timeout).unwrap();
    (server, client)
}

fn installed_session_survives_restart(aligned: bool) {
    let src = super::tests::fresh_dir("installed-source");
    let dst = super::tests::fresh_dir("installed-destination");
    let image = {
        let (log, service) = group_commit_service(src.path());
        let (server, mut client) = serve_without_reaper(service);
        let (sid, _) = client
            .session_open_fenced(60_000, JobId::new(1, 1), 1, 1)
            .unwrap();
        assert_eq!((sid, log.last_index()), (1, 1));
        server
            .service()
            .encode_snapshot(log.last_index(), log.leader_term())
            .unwrap()
    };
    let (checkpoint, id, tail) = {
        let (log, service) = group_commit_service(dst.path());
        if aligned {
            assert_eq!(ordinary_session(&service), 1);
            assert_eq!(open_fenced_session(&service), 2);
        }
        let prior = if aligned { 2 } else { 0 };
        assert_eq!(log.last_index(), prior);
        assert_eq!(service.restore_snapshot(&image).unwrap().0, 1);
        let (server, mut client) = serve_without_reaper(service);
        let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "installed", 1);
        req.durable_default = true;
        let id = client.create_or_open(&req).unwrap().object_id;
        assert_eq!(client.counter_add(id, 7, true).unwrap(), 7);
        let tail = log.last_index();
        assert_eq!(tail, 2 + prior);
        (
            server
                .service()
                .encode_snapshot(tail, log.leader_term())
                .unwrap(),
            id,
            tail,
        )
    };

    let (log, service) = group_commit_service(dst.path());
    let reopened = log.last_index();
    assert_eq!(service.restore_snapshot(&checkpoint).unwrap().0, tail);
    let replayed = service.sync_from_log().unwrap();
    let (_server, mut client) = serve_without_reaper(service);
    let serving = log.last_index();
    let value = client
        .counter_get(id, false)
        .map_err(|err| err.status_code());
    let removed = client.close_session(1).unwrap();
    assert_eq!(
        (reopened, replayed, serving, value, removed),
        (tail, tail, tail, Ok(7), 1)
    );
}

#[test]
fn installed_session_on_a_fresh_wal_keeps_its_counter() {
    installed_session_survives_restart(false);
}

#[test]
fn installed_session_replacing_a_different_open_keeps_its_counter() {
    installed_session_survives_restart(true);
}

#[test]
fn recovery_leaves_a_counter_owned_by_a_compacted_fenced_open() {
    let dir = super::tests::fresh_dir("compacted-open");
    let (snapshot, id, tail) = {
        let (log, service) = group_commit_service(dir.path());
        let (server, mut client) = serve_without_reaper(service);
        let (sid, _) = client
            .session_open_fenced(60_000, JobId::new(1, 1), 1, 1)
            .unwrap();
        assert_eq!((sid, log.last_index()), (1, 1));
        let image = server
            .service()
            .encode_snapshot(1, log.leader_term())
            .unwrap();
        log.compact_up_to(1).unwrap();
        let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "compacted", sid);
        req.durable_default = true;
        let id = client.create_or_open(&req).unwrap().object_id;
        assert_eq!(client.counter_add(id, 7, true).unwrap(), 7);
        assert_eq!(log.last_index(), 3);
        drop(client);
        server.shutdown();
        (image, id, log.last_index())
    };

    {
        // Without the compacted prefix, a server cannot establish orphan ownership.
        let (log, service) = group_commit_service(dir.path());
        let (_server, mut client) = serve_without_reaper(service);
        assert_eq!(client.counter_get(id, false).unwrap(), 7);
        assert_eq!(log.last_index(), tail);
    }
    let (log, service) = group_commit_service(dir.path());
    let reopened = log.last_index();
    assert_eq!(service.restore_snapshot(&snapshot).unwrap().0, 1);
    let replayed = service.sync_from_log().unwrap();
    let (_server, mut client) = serve_without_reaper(service);
    let value = client
        .counter_get(id, false)
        .map_err(|err| err.status_code());
    let removed = client.close_session(1).unwrap();
    assert_eq!((reopened, replayed, value, removed), (tail, tail, Ok(7), 1));
}

#[test]
fn replay_without_serving_leaves_the_ordinary_orphan_in_the_wal() {
    let dir = super::tests::fresh_dir("replay-only");
    let id = {
        let (_, service) = group_commit_service(dir.path());
        attached_counter(&service, ordinary_session(&service))
    };
    for _ in 0..2 {
        let (log, service) = group_commit_service(dir.path());
        assert_eq!(service.sync_from_log().unwrap(), 2);
        assert!(service.lookup_object_unchecked(id).is_ok());
        assert_eq!((log.last_index(), delete_count(&log, id)), (2, 0));
    }
}

#[test]
fn replay_collects_only_until_the_first_server_takes_the_service() {
    let dir = super::tests::fresh_dir("first-server");
    let (log, service) = group_commit_service(dir.path());
    let empty = service.encode_snapshot(0, log.leader_term()).unwrap();
    let sid = ordinary_session(&service);
    let first = attached_counter(&service, sid);
    let withdrawn = attached_counter(&service, sid);
    service.restore_snapshot(&empty).unwrap();
    assert_eq!(service.sync_from_log().unwrap(), 3);
    // One candidate disappears between replay and bind.
    let entry = service.lookup_object_unchecked(withdrawn).unwrap();
    assert!(
        service
            .delete_local_session_object(&mut RequestCtx::default(), &entry)
            .unwrap()
    );
    let service = Arc::new(service);
    let bind = || {
        crate::DataServer::bind(
            crate::ListenEndpoint::Tcp("127.0.0.1:0".into()),
            service.clone(),
        )
        .unwrap()
    };
    let _first_server = bind();
    assert_eq!(
        (
            log.last_index(),
            delete_count(&log, first),
            delete_count(&log, withdrawn)
        ),
        (5, 1, 1)
    );

    let second = attached_counter(&service, ordinary_session(&service));
    service.restore_snapshot(&empty).unwrap();
    assert_eq!(service.sync_from_log().unwrap(), 7);
    let _second_server = bind();
    assert!(service.lookup_object_unchecked(second).is_ok());
    assert_eq!((log.last_index(), delete_count(&log, second)), (7, 0));
}

thread_local! {
    pub(super) static AFTER_CREATE_COMMIT: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
    pub(super) static WAIT_TIME: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
    pub(super) static AFTER_SYNC_OPEN: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
    pub(super) static AFTER_OPEN_SETTLED: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
    pub(super) static AFTER_CREATE_MARKED: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
    pub(super) static READ_WAIT: std::cell::Cell<Option<std::sync::mpsc::Sender<u64>>> =
        const { std::cell::Cell::new(None) };
    pub(super) static AT_READ_DEADLINE: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
    pub(super) static AFTER_ADD_LOOKUP: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    pub(super) static AFTER_CATALOG_INSERT: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
    pub(super) static BEFORE_CREATE_ROLLBACK: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

#[derive(Default)]
pub(super) struct ReadWaitTime(Option<Instant>);

impl ReadWaitTime {
    pub(super) fn contended(&mut self, id: u64) {
        self.0.get_or_insert_with(Instant::now);
        if let Some(seen) = READ_WAIT.take() {
            let _ = seen.send(id);
        }
    }
}

impl Drop for ReadWaitTime {
    fn drop(&mut self) {
        if let Some(start) = self.0 {
            WAIT_TIME.set(WAIT_TIME.get() + start.elapsed());
        }
    }
}

type Voter = Arc<RaftNode<DataRaftStateMachine>>;

pub(super) fn three_voters() -> (Vec<Voter>, usize) {
    three_voters_in(None)
}

fn three_voters_in(dir: Option<&std::path::Path>) -> (Vec<Voter>, usize) {
    use rvisor_infra_log::raft::BoundRaftNode;

    let voters: Vec<_> = (1..=3)
        .map(|id| (id, BoundRaftNode::bind_ephemeral().unwrap()))
        .collect();
    let membership =
        ClusterConfig::voters_only(voters.iter().map(|(id, b)| (*id, b.addr)).collect());
    let nodes: Vec<_> = voters
        .into_iter()
        .map(|(id, bound)| {
            let path = dir.map(|d| d.join(id.to_string()));
            let mode = if path.is_some() {
                WalDurability::WriteOnly
            } else {
                WalDurability::InMemory
            };
            let mut cfg = RaftConfig::new(id, membership.clone(), mode, path);
            cfg.default_timeout = Duration::from_millis(500);
            cfg.election_timeout_min_ms = 1_000;
            cfg.election_timeout_max_ms = 2_000;
            cfg.check_quorum_timeout_ms = 5_000;
            Arc::new(RaftNode::spawn(cfg, DataRaftStateMachine::default(), Some(bound)).unwrap())
        })
        .collect();
    let deadline = Instant::now() + Duration::from_secs(15);
    let leader = loop {
        if let Some(node) = nodes.iter().position(|n| n.is_leader()) {
            break node;
        }
        assert!(Instant::now() < deadline, "no elected leader");
        std::thread::sleep(Duration::from_millis(10));
    };
    (nodes, leader)
}

pub(super) fn publisher_cluster() -> (Vec<Voter>, Voter, DataService) {
    publisher_on(three_voters())
}

fn publisher_on((nodes, leader): (Vec<Voter>, usize)) -> (Vec<Voter>, Voter, DataService) {
    let leader = &nodes[leader];
    let service = DataService::with_raft_log(
        DataServiceConfig::default(),
        Arc::new(
            RaftDataLog::from_node(leader.clone())
                .with_proposal_timeout(Duration::from_millis(500)),
        ),
        Arc::new(MemoryStore::new()),
        Arc::new(crate::ManualClock::new(1000)),
    )
    .unwrap();
    let leader = leader.clone();
    (nodes, leader, service)
}

fn publish_after_insert(
    server: &crate::DataServerHandle,
    namespace: &str,
    after_insert: Box<dyn FnOnce()>,
) -> Result<(), DataError> {
    AFTER_CATALOG_INSERT.set(Some(after_insert));
    let mut req = BinWriter::new();
    CreateOrOpenReq::ephemeral(ObjectKind::Counter, namespace, 0).encode(&mut req);
    server
        .service()
        .dispatch_frame(
            Opcode::CreateOrOpenObject,
            0,
            1,
            req.into_vec(),
            &mut BinWriter::new(),
        )
        .0
}

#[test]
fn publisher_reports_timeout_when_a_helper_logged_its_create() {
    let (nodes, leader, service) = publisher_cluster();
    let (server, mut helper) = serve_without_reaper(service);
    let seed = helper
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "publish",
            "seed",
        ))
        .unwrap()
        .object_id;
    assert_eq!(seed, 1);
    let service = server.service().clone();
    let term = leader.leader_term();
    let answer = publish_after_insert(
        &server,
        "resync",
        Box::new(move || {
            let entry = service.lookup_object_unchecked(seed + 1).unwrap();
            service
                .ensure_object_logged(&mut RequestCtx::default(), &entry)
                .unwrap();
            assert_eq!(helper.counter_add(seed + 1, 9, true).unwrap(), 9);
            service.recover_leadership().unwrap();
            assert_eq!(helper.counter_get(seed + 1, false).unwrap(), 9);
        }),
    );
    assert_eq!(leader.leader_term(), term);
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");

    // A helper's parked SET instead makes the publisher time out at the gate.
    let mut helper = crate::DataClient::connect(server.bound_addr()).unwrap();
    let timeout = Some(Duration::from_secs(8));
    helper.set_timeouts(timeout, timeout).unwrap();
    let followers: Vec<_> = nodes
        .iter()
        .filter(|n| !Arc::ptr_eq(n, &leader))
        .cloned()
        .collect();
    let service = server.service().clone();
    let answer = publish_after_insert(
        &server,
        "gate-timeout",
        Box::new(move || {
            let entry = service.lookup_object_unchecked(seed + 2).unwrap();
            service
                .ensure_object_logged(&mut RequestCtx::default(), &entry)
                .unwrap();
            assert_eq!(helper.counter_add(seed + 2, 9, true).unwrap(), 9);
            for node in followers {
                node.set_partitioned(true);
            }
            assert!(matches!(
                helper.counter_set(seed + 2, 10, true),
                Err(DataError::Timeout(_))
            ));
        }),
    );
    for node in &nodes {
        node.set_partitioned(false);
    }
    assert!(
        matches!(&answer, Err(DataError::Timeout(msg)) if msg == "waiting for a preceding durable write"),
        "{answer:?}"
    );
}

#[test]
fn publisher_reports_timeout_when_a_helpers_timed_out_create_commits() {
    let (nodes, leader, service) = publisher_cluster();
    let (server, mut helper) = serve_without_reaper(service);
    let seed = helper
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "seed",
            "counter",
        ))
        .unwrap();
    let id = seed.object_id + 1;
    let term = leader.leader_term();
    let index = leader.applied_index() + 1;
    let svc = server.service().clone();
    let voters = nodes.clone();
    let followers: Vec<_> = nodes
        .iter()
        .filter(|n| !Arc::ptr_eq(n, &leader))
        .cloned()
        .collect();
    let answer = publish_after_insert(
        &server,
        "late",
        Box::new(move || {
            let entry = svc.lookup_object_unchecked(id).unwrap();
            for node in &followers {
                node.set_partitioned(true);
            }
            let add = svc.ensure_object_logged(&mut RequestCtx::default(), &entry);
            for node in &followers {
                node.set_partitioned(false);
            }
            assert!(matches!(add, Err(DataError::Timeout(_))), "{add:?}");
            let until = Instant::now() + Duration::from_secs(8);
            while voters.iter().any(|n| n.applied_index() < index) {
                assert!(Instant::now() < until, "CREATE did not reach every voter");
                std::thread::sleep(Duration::from_millis(1));
            }
            svc.recover_leadership().unwrap();
            assert_eq!(helper.counter_get(id, false).unwrap(), 0);
            assert_eq!(helper.counter_add(id, 9, true).unwrap(), 9);
            assert_eq!(helper.counter_get(id, false).unwrap(), 9);
        }),
    );
    assert_eq!(leader.leader_term(), term);
    let mut client = crate::DataClient::connect(server.bound_addr()).unwrap();
    let timeout = Some(Duration::from_secs(8));
    client.set_timeouts(timeout, timeout).unwrap();
    let list = client.list_objects("late", None).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].object_id, id);
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
}

#[test]
fn reused_session_number_only_owns_the_counter_created_after_its_open() {
    let dir = super::tests::fresh_dir("reused-session");
    let (sid, orphan) = {
        let (_log, service) = group_commit_service(dir.path());
        let sid = ordinary_session(&service);
        (sid, attached_counter(&service, sid))
    };
    let owned = {
        let log = LocalWalDataLog::open(dir.path(), crate::DurabilityMode::WalFdatasyncGroupCommit)
            .unwrap();
        // Model the second boot of an older service (pre-#2276), which had no session ID floor
        // and replayed CREATE without a sweep. Append its real OPEN and CREATE payloads to the
        // same on-disk WAL so recovery still handles a legacy WAL with a reused session ID.
        let producer = DataService::in_memory();
        for record in log.replay_from(1).unwrap() {
            if record.payload.first() == Some(&WAL_CMD_SESSION_ID_FLOOR) {
                continue;
            }
            producer
                .apply_wal_command(
                    &record.payload,
                    None,
                    SessionReplayMode::LocalCompactedPrefix,
                )
                .unwrap();
        }
        assert_eq!(open_fenced_session(&producer), sid);
        let owned = attached_counter(&producer, sid);
        for record in producer.log().replay_from(1).unwrap() {
            log.append(&record.payload).unwrap();
        }
        owned
    };
    let after_close = {
        let (log, service) = group_commit_service(dir.path());
        assert_eq!(log.last_index(), 4);
        service.start_serving().unwrap();
        assert_eq!(log.last_index(), 5);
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
        assert_eq!(
            service
                .close_session(&mut RequestCtx::default(), sid)
                .unwrap(),
            1
        );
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
    let (log, service) = group_commit_service(dir.path());
    service.start_serving().unwrap();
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
        let (log, service) = group_commit_service(dir.path());
        let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "close", 44);
        req.durable_default = true;
        req.home_region = DataServiceConfig::default().region_name;
        let mut create = BinWriter::new();
        encode_wal_create_object(&mut create, 77, &req, 0, 0, None);
        log.append(create.as_slice()).unwrap();
        service.sessions.lock().unwrap().raise_next_session_id(44);
        assert_eq!(open_fenced_session(&service), 44);
    }
    let (log, service) = group_commit_service(dir.path());
    assert_eq!(log.last_index(), 2);
    service.start_serving().unwrap();
    assert_eq!(log.last_index(), 3);
    assert!(matches!(
        service.lookup_object_unchecked(77),
        Err(DataError::NotFound(_))
    ));
    assert_eq!(delete_count(&log, 77), 1);
    assert_eq!(
        service
            .close_session(&mut RequestCtx::default(), 44)
            .unwrap(),
        0
    );
}

#[test]
fn simultaneous_local_closes_count_each_object_once() {
    let dir = super::tests::fresh_dir("two-closes");
    let (log, service) = group_commit_service(dir.path());
    let service = Arc::new(service);
    let sid = ordinary_session(&service);
    let a = attached_counter(&service, sid);
    let entry = service.lookup_object_unchecked(a).unwrap();
    let gate = service
        .durable_gate(&RequestCtx::default(), &entry)
        .unwrap();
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
        std::thread::spawn(move || service.close_session(&mut RequestCtx::default(), sid))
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
    let (log, service) = group_commit_service(dir.path());
    assert!(!service.sessions.lock().unwrap().contains(sid));
    for id in [a, b] {
        assert!(matches!(
            service.lookup_object_unchecked(id),
            Err(DataError::NotFound(_))
        ));
        assert_eq!(delete_count(&log, id), 1);
    }
}

#[test]
fn binding_after_seed_checkpoint_replay_deletes_the_ordinary_sessions_counter() {
    let dir = super::tests::fresh_dir("seed-checkpoint");
    let (checkpoint, id) = {
        let (log, service) = group_commit_service(dir.path());
        let (server, mut client) = serve_without_reaper(service);
        client
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Counter,
                "recovery",
                "seed",
            ))
            .unwrap();
        assert_eq!(log.last_index(), 1);
        let checkpoint = server
            .service()
            .encode_snapshot(1, log.leader_term())
            .unwrap();
        let (sid, _) = client.open_session(60_000, "ordinary").unwrap();
        let id = attached_counter(server.service(), sid);
        assert_eq!(client.counter_add(id, 7, true).unwrap(), 7);
        assert_eq!(log.last_index(), 4);
        (checkpoint, id)
    };
    let (log, boot) = group_commit_service(dir.path());
    assert_eq!(boot.restore_snapshot(&checkpoint).unwrap().0, 1);
    assert_eq!(boot.sync_from_log().unwrap(), 4);
    assert_eq!(log.last_index(), 4);
    let (_server, mut client) = serve_without_reaper(boot);
    let read = client
        .counter_get(id, false)
        .map_err(|err| err.status_code());
    assert_eq!(
        (read, log.last_index(), delete_count(&log, id)),
        (Err(crate::error::StatusCode::NotFound), 5, 1)
    );
}

#[test]
fn a_timed_out_create_retires_the_gate_for_writers_holding_the_entry() {
    let (nodes, leader, service) = publisher_cluster();
    let (server, _) = serve_without_reaper(service);
    let original = Arc::new(OnceLock::new());
    let observed = original.clone();
    let svc = server.service().clone();
    let followers: Vec<_> = nodes
        .iter()
        .filter(|n| !Arc::ptr_eq(n, &leader))
        .cloned()
        .collect();
    let answer = publish_after_insert(
        &server,
        "gate",
        Box::new(move || {
            observed.get_or_init(|| svc.lookup_object_unchecked(1).unwrap());
            for node in followers {
                node.set_partitioned(true);
            }
        }),
    );
    for node in &nodes {
        node.set_partitioned(false);
    }
    let entry = original.get().unwrap();
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
    let refusal = server
        .service()
        .durable_gate(&RequestCtx::default(), entry)
        .map(drop);
    assert!(
        matches!(&refusal, Err(DataError::NotFound(reason)) if reason == "creation of object 1 was not confirmed"),
        "{refusal:?}"
    );
    assert!(matches!(
        server.service().open_existing(&RequestCtx::default(), entry),
        Err(DataError::NotLeader { msg, .. }) if msg == UNCONFIRMED
    ));
}

#[test]
fn publisher_keeps_a_logged_entry_when_its_gate_refuses_the_create() {
    let (_nodes, _leader, service) = publisher_cluster();
    let (server, mut helper) = serve_without_reaper(service);
    let svc = server.service().clone();
    let answer = publish_after_insert(
        &server,
        "logged",
        Box::new(move || {
            let entry = svc.lookup_object_unchecked(1).unwrap();
            svc.ensure_object_logged(&mut RequestCtx::default(), &entry)
                .unwrap();
            assert_eq!(helper.counter_add(1, 9, true).unwrap(), 9);
            svc.signal_shutdown();
        }),
    );
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
    let entry = server.service().lookup_object_unchecked(1).unwrap();
    let PrimitiveBody::Counter(counter) = &entry.body else {
        unreachable!()
    };
    assert_eq!(counter.get(), 9);
}

pub(super) fn dispatch_add(svc: &DataService, id: u64) -> Result<i64, DataError> {
    let mut req = BinWriter::new();
    req.write_u64(id);
    req.write_i64(7);
    let mut out = BinWriter::new();
    svc.dispatch_frame(
        Opcode::CounterAdd,
        FLAG_DURABLE,
        1,
        req.into_vec(),
        &mut out,
    )
    .0?;
    BinReader::new(out.as_slice()).read_i64()
}

pub(super) fn wait_for(mut ready: impl FnMut() -> bool) -> bool {
    let until = Instant::now() + Duration::from_secs(8);
    while !ready() {
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

type FinishPublisher<'a> = Box<dyn FnOnce() -> Result<CreateOrOpenResp, DataError> + 'a>;

const UNCONFIRMED: &str = "the object's creation is not confirmed";

fn pending_counter() -> CreateOrOpenReq {
    CreateOrOpenReq::named(ObjectKind::Counter, "pending", "counter")
}

fn partition_followers(nodes: &[Voter], leader: &Voter, partition: bool) {
    for node in nodes.iter().filter(|n| !Arc::ptr_eq(n, leader)) {
        node.set_partitioned(partition);
    }
}

fn create_indices(service: &DataService, id: u64) -> Vec<u64> {
    let mut prefix = BinWriter::new();
    prefix.write_u8(WAL_CMD_CREATE_OBJECT);
    prefix.write_u64(id);
    service
        .log()
        .replay_from(1)
        .unwrap()
        .into_iter()
        .filter(|entry| entry.payload.starts_with(prefix.as_slice()))
        .map(|entry| entry.index)
        .collect()
}

fn with_paused_publisher(
    (nodes, leader, service): (Vec<Voter>, Voter, DataService),
    check: impl FnOnce(
        &DataService,
        &[Voter],
        &Voter,
        &mut crate::DataClient,
        &mut crate::DataClient,
        FinishPublisher<'_>,
    ),
) {
    let (server, mut client) = serve_without_reaper(service);
    let followers: Vec<_> = nodes.iter().filter(|n| !Arc::ptr_eq(n, &leader)).collect();
    let follower = DataService::from_raft_node(
        DataServiceConfig::default(),
        followers[0].clone(),
        HashMap::new(),
        Arc::new(MemoryStore::new()),
        Arc::new(crate::ManualClock::new(1000)),
    )
    .unwrap();
    let (_follower_server, mut observer) = serve_without_reaper(follower);
    let term = leader.leader_term();
    std::thread::scope(|scope| {
        let svc = server.service();
        let (hook, inserted, release) = super::parked_export::pause();
        let publish_req = pending_counter();
        let publisher = scope.spawn(move || {
            AFTER_CATALOG_INSERT.set(Some(hook));
            let mut body = BinWriter::new();
            publish_req.encode(&mut body);
            let mut out = BinWriter::new();
            svc.dispatch_frame(Opcode::CreateOrOpenObject, 0, 1, body.into_vec(), &mut out)
                .0?;
            CreateOrOpenResp::decode(&mut BinReader::new(out.as_slice()))
        });
        let finish: FinishPublisher<'_> = Box::new(move || {
            let _ = release.send(());
            publisher.join().unwrap()
        });
        if let Err(err) = inserted.recv_timeout(Duration::from_secs(8)) {
            let publisher = finish();
            panic!("publisher missed catalog insertion: {err}, {publisher:?}");
        }
        check(svc, &nodes, &leader, &mut client, &mut observer, finish);
    });
    assert_eq!(leader.leader_term(), term);
}

#[test]
fn named_opener_before_publication_refuses_without_appending() {
    let dir = super::tests::fresh_dir("publisher-voters");
    let (nodes, leader) = three_voters_in(Some(dir.path()));
    let wal = dir.path().join((leader + 1).to_string()).join("raft.wal");
    // RaftNode::last_index reports the commit index and cannot see an isolated proposal.
    let tail = || {
        let copy = super::tests::fresh_dir("publisher-tail");
        std::fs::copy(&wal, copy.path().join("raft.wal")).unwrap();
        let (_, state) = rvisor_infra_log::raft::RaftWal::open_and_recover(
            copy.path(),
            WalDurability::WriteOnly,
        )
        .unwrap();
        state.entries.last().unwrap().index
    };
    with_paused_publisher(
        publisher_on((nodes, leader)),
        |svc, nodes, leader, client, follower, finish| {
            let open = |c: &mut crate::DataClient, flags| {
                c.open_object_with_flags("pending", "counter", Some(ObjectKind::Counter), flags)
                    .map(|r| r.object_id)
                    .map_err(|e| e.status_code())
            };
            let before = tail();
            partition_followers(nodes, leader, true);
            let start = Instant::now();
            let answer = client.create_or_open(&pending_counter());
            let elapsed = start.elapsed();
            let after = tail();
            partition_followers(nodes, leader, false);
            // On the old submitting opener its timed-out proposal can now reach every voter.
            if after > before {
                wait_for(|| nodes.iter().all(|n| n.applied_index() > before));
            }
            let stale = open(follower, FLAG_STALE_OK);
            let linear = open(client, 0);
            let published = finish().unwrap();
            let id = published.object_id;
            let committed = wait_for(|| {
                nodes
                    .iter()
                    .all(|n| n.applied_index() >= leader.last_index())
            });
            let indices = create_indices(svc, id);
            assert!(
                matches!(&answer, Err(DataError::NotLeader { msg, .. }) if msg == UNCONFIRMED),
                "{answer:?} after {elapsed:?}, indices {before}->{after}, follower={stale:?}, leader={linear:?}, CREATEs={indices:?}"
            );
            assert!(elapsed < Duration::from_millis(250), "{elapsed:?}");
            assert_eq!((before, after), (1, 1));
            assert_eq!(
                (stale, linear),
                (
                    Err(crate::StatusCode::NotFound),
                    Err(crate::StatusCode::NotFound)
                )
            );
            assert!(published.created && committed);
            assert_eq!(
                (open(client, 0), open(follower, FLAG_STALE_OK)),
                (Ok(id), Ok(id))
            );
            assert_eq!(client.counter_get(id, false).unwrap(), 0);
            assert_eq!(indices, [before + 1]);
        },
    );
}

fn behind_publishing_counter(heal_before_timeout: bool) {
    let (nodes, leader, mut service) = publisher_cluster();
    service.cfg.time_durable_writes = true;
    let (server, mut publisher) = serve_without_reaper(service);
    let svc = server.service();
    svc.recover_leadership().unwrap();
    let before = leader.commit_index();
    let term = leader.leader_term();
    let mut opener = crate::DataClient::connect(server.bound_addr()).unwrap();
    opener
        .set_timeouts(Some(Duration::from_secs(8)), Some(Duration::from_secs(8)))
        .unwrap();
    partition_followers(&nodes, &leader, true);
    let publishing = std::thread::spawn(move || publisher.create_or_open(&pending_counter()));
    let in_commit = wait_for(|| {
        publishing.is_finished()
            || svc
                .lookup_object_unchecked(1)
                .is_ok_and(|entry| entry.wal_create_mu.try_lock().is_err())
    }) && !publishing.is_finished();
    let waits = svc.durable_timing().gate_waits;
    let opening = std::thread::spawn(move || (opener.create_or_open(&pending_counter()), opener));
    let waiting = wait_for(|| {
        svc.durable_timing().gate_waits > waits || opening.is_finished() || publishing.is_finished()
    }) && svc.durable_timing().gate_waits > waits
        && !opening.is_finished()
        && !publishing.is_finished();
    if heal_before_timeout {
        partition_followers(&nodes, &leader, false);
    }
    let published = publishing.join().unwrap();
    let (opened, mut opener) = opening.join().unwrap();
    partition_followers(&nodes, &leader, false);
    assert!(
        in_commit && waiting,
        "in_commit={in_commit}, waiting={waiting}, publisher={published:?}, opener={opened:?}"
    );
    assert!(wait_for(|| nodes
        .iter()
        .all(|n| n.applied_index() > before)));
    assert_eq!(leader.leader_term(), term);
    let creates = create_indices(svc, 1);
    if heal_before_timeout {
        let published = published.unwrap();
        let opened = opened.unwrap();
        assert!(published.created && !opened.created);
        assert_eq!((published.object_id, opened.object_id), (1, 1));
    } else {
        assert!(
            matches!(published, Err(DataError::Timeout(_))),
            "{published:?}"
        );
        let recovered = svc.recover_leadership().unwrap();
        let reopened = opener.create_or_open(&pending_counter()).unwrap();
        assert!(
            matches!(&opened, Err(DataError::NotLeader { msg, .. }) if msg == UNCONFIRMED),
            "{opened:?}, CREATEs={creates:?}, recovered={recovered}, reopened={reopened:?}"
        );
        assert_eq!((reopened.object_id, reopened.created), (1, false));
    }
    assert_eq!(creates, [2]);
    assert_eq!((before, leader.last_index()), (1, 2));
}

#[test]
fn named_opener_waiting_for_a_timed_out_publisher_refuses_confirmation() {
    behind_publishing_counter(false);
}

#[test]
fn named_opener_waiting_for_a_committed_publisher_observes_its_id() {
    behind_publishing_counter(true);
}

#[test]
fn publisher_rollback_preserves_the_held_writers_resync_refusal() {
    with_paused_publisher(
        publisher_cluster(),
        |svc, nodes, leader, client, follower, finish| {
            let id = 1;
            let entry = svc.lookup_object_unchecked(id).unwrap();
            partition_followers(nodes, leader, true);
            let helper = svc.ensure_object_logged(&mut RequestCtx::default(), &entry);
            partition_followers(nodes, leader, false);
            let committed = wait_for(|| nodes.iter().all(|n| n.applied_index() == 2));
            let handle = follower.open_object_with_flags(
                "pending",
                "counter",
                Some(ObjectKind::Counter),
                FLAG_STALE_OK,
            );
            if !matches!(helper, Err(DataError::Timeout(_)))
                || !committed
                || !matches!(&handle, Ok(r) if r.object_id == id)
            {
                let published = finish();
                panic!(
                    "add={helper:?}, committed={committed}, open={handle:?}, publisher={published:?}"
                );
            }
            let recovered = svc.recover_leadership();
            let open = client.open_object("pending", "counter", Some(ObjectKind::Counter));
            let publisher = finish();
            let held = svc.durable_gate(&RequestCtx::default(), &entry).map(drop);
            assert_eq!((recovered.unwrap(), open.unwrap().object_id), (2, id));
            assert!(
                matches!(publisher, Err(DataError::Timeout(_))),
                "{publisher:?}"
            );
            let before = leader.applied_index();
            let fresh = client
                .open_object("pending", "counter", Some(ObjectKind::Counter))
                .unwrap()
                .object_id;
            let added = client.counter_add(fresh, 7, true).unwrap();
            assert_eq!(
                (fresh, before, added, leader.applied_index()),
                (id, 2, 7, 3)
            );
            assert!(
                matches!(&held, Err(DataError::NotLeader {msg, ..}) if msg == "object state was replaced by a resync"),
                "{held:?}"
            );
        },
    );
}

fn bind_after_two_replays(skip_record: bool) {
    let src = super::tests::fresh_dir("split-source");
    let dst = super::tests::fresh_dir("split-destination");
    let (source, service) = group_commit_service(src.path());
    let (server, mut client) = serve_without_reaper(service);
    let named = |name| CreateOrOpenReq::named(ObjectKind::Counter, "split", name);
    client.create_or_open(&named("seed")).unwrap();
    let image = server
        .service()
        .encode_snapshot(1, source.leader_term())
        .unwrap();
    client.create_or_open(&named("second")).unwrap();
    if skip_record {
        client.create_or_open(&named("third")).unwrap();
    }
    let first_end = source.last_index();
    let (sid, _) = client.open_session(60_000, "ordinary").unwrap();
    let id = attached_counter(server.service(), sid);
    assert_eq!(client.counter_add(id, 7, true).unwrap(), 7);
    let (log, boot) = group_commit_service(dst.path());
    assert_eq!(boot.restore_snapshot(&image).unwrap().0, 1);
    for e in source.replay_from(1).unwrap() {
        assert_eq!(log.append(&e.payload).unwrap(), e.index);
        if e.index == first_end {
            if skip_record {
                log.compact_up_to(2).unwrap();
            }
            assert_eq!(boot.sync_from_log().unwrap(), first_end);
        }
    }
    assert_eq!(boot.sync_from_log().unwrap(), first_end + 3);
    let (_server, mut bound) = serve_without_reaper(boot);
    let read = bound.counter_get(id, false).map_err(|e| e.status_code());
    let observed = (id, read, delete_count(&log, id), log.last_index());
    if skip_record {
        assert_eq!(observed, (4, Ok(7), 0, 6));
    } else {
        assert_eq!(observed, (3, Err(crate::error::StatusCode::NotFound), 1, 6));
    }
}

#[test]
fn binding_after_split_checkpoint_replay_deletes_the_ordinary_counter() {
    bind_after_two_replays(false);
}

#[test]
fn contiguous_replay_after_a_gap_keeps_the_ordinary_counter() {
    bind_after_two_replays(true);
}

#[derive(Clone, Copy)]
enum EphemeralEnd {
    Delete,
    SessionClose,
    Expiry,
}

fn retire_after_failed_lazy_create(end: EphemeralEnd) {
    let dir = super::tests::fresh_dir("lazy-create");
    let clock = Arc::new(crate::ManualClock::new(1000));
    let log = Arc::new(
        LocalWalDataLog::open(dir.path(), crate::DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    );
    let svc = DataService::open(
        DataServiceConfig::default(),
        log.clone(),
        Arc::new(MemoryStore::new()),
        clock.clone(),
    )
    .unwrap();
    let (server, mut client) = serve_without_reaper(svc);
    let sid = if matches!(end, EphemeralEnd::SessionClose) {
        client.open_session(60_000, "ordinary").unwrap().0
    } else {
        0
    };
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "lazy", sid);
    if matches!(end, EphemeralEnd::Expiry) {
        req.ttl_ms = 5;
    }
    let id = client.create_or_open(&req).unwrap().object_id;
    let base = u64::from(matches!(end, EphemeralEnd::SessionClose));
    assert_eq!(client.counter_add(id, 11, false).unwrap(), 11);
    assert_eq!(log.last_index(), base);
    log.fail_next_syncs(2);
    let set = client.counter_set(id, 90, true);
    assert!(matches!(set, Err(DataError::Timeout(_))), "{set:?}");
    let results = [0, 1].map(|_| {
        let removed = match end {
            EphemeralEnd::Delete => client.delete_object(id).map(u32::from),
            EphemeralEnd::SessionClose => client.close_session(sid),
            EphemeralEnd::Expiry => {
                clock.advance_ms(10);
                server.service().tick_reaper();
                Ok(0)
            }
        }
        .map_err(|e| e.status_code());
        let read = client.counter_get(id, false).map_err(|e| e.status_code());
        (removed, read, log.last_index())
    });
    let first = u32::from(!matches!(end, EphemeralEnd::Expiry));
    assert_eq!(
        results,
        [
            (Ok(first), Err(crate::StatusCode::NotFound), base + 1),
            (Ok(0), Err(crate::StatusCode::NotFound), base + 1)
        ]
    );
}

#[test]
fn delete_after_failed_lazy_create_retires_the_published_counter() {
    retire_after_failed_lazy_create(EphemeralEnd::Delete);
}

#[test]
fn session_close_after_failed_lazy_create_retires_the_published_counter() {
    retire_after_failed_lazy_create(EphemeralEnd::SessionClose);
}

#[test]
fn expiry_after_failed_lazy_create_retires_the_published_counter() {
    retire_after_failed_lazy_create(EphemeralEnd::Expiry);
}

#[test]
fn local_named_opener_waits_for_the_publishers_group_commit() {
    let dir = super::tests::fresh_dir("waiting-opener");
    let (log, mut service) = group_commit_service(dir.path());
    service.cfg.time_durable_writes = true;
    let (server, mut publisher) = serve_without_reaper(service);
    let mut opener = crate::DataClient::connect(server.bound_addr()).unwrap();
    opener
        .set_timeouts(Some(Duration::from_secs(8)), Some(Duration::from_secs(8)))
        .unwrap();
    log.set_bench_sync_delay(Duration::from_millis(300));
    let publishing = std::thread::spawn(move || publisher.create_or_open(&pending_counter()));
    let submitted = wait_for(|| log.last_index() == 1 || publishing.is_finished());
    let waits = server.service().durable_timing().gate_waits;
    let opening = std::thread::spawn(move || opener.create_or_open(&pending_counter()));
    let waiting = wait_for(|| {
        server.service().durable_timing().gate_waits > waits
            || publishing.is_finished()
            || opening.is_finished()
    }) && server.service().durable_timing().gate_waits > waits
        && !publishing.is_finished()
        && !opening.is_finished();
    let published = publishing.join().unwrap();
    let opened = opening.join().unwrap();
    let published = published.unwrap();
    let opened = opened.unwrap();
    assert!(submitted && waiting);
    assert!(published.created && !opened.created);
    assert_eq!(published.object_id, opened.object_id);
    drop((server, log));
    let (log, service) = group_commit_service(dir.path());
    assert_eq!(log.last_index(), 1);
    assert_eq!(create_indices(&service, opened.object_id), [1]);
}

#[path = "publication.rs"]
mod publication;

#[path = "pending_by_id.rs"]
mod pending_by_id;
