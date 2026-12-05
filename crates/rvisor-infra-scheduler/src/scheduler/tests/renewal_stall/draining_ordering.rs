use super::*;

fn send_telemetry(stream: &mut TcpStream, join: &JoinResponse, corr: u64, draining: bool) {
    write_worker_frame(
        stream,
        &WorkerMessage::TelemetryBatch(rvisor_protocol::TelemetryBatch {
            worker_id: join.worker_id,
            lease_term: join.lease_term,
            region_id: 0,
            az_id: 0,
            vpc_id: 0,
            free_cpu_millis: 4_000,
            free_memory_mib: 8_192,
            active_jobs: 0,
            pending_exits: 0,
            draining,
            drain_deadline_ms: 0,
            reclaim_notice_received: false,
            reclaim_deadline_ms: 0,
            exposure_bytes: 0,
            drain_rate_bps: 0,
            watermarks: Vec::new(),
            job_activity: Vec::new(),
        }),
        corr,
    )
    .unwrap();
}

fn renew_with_draining(stream: &mut TcpStream, join: &JoinResponse, corr: u64, draining: bool) {
    write_worker_frame(
        stream,
        &WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
            worker_id: join.worker_id,
            current_lease_term: join.lease_term,
            draining,
            drain_until_ms: 0,
        }),
        corr,
    )
    .unwrap();
    let (reply_corr, reply) = try_read(stream).expect("renewal reply");
    assert_eq!(reply_corr, corr);
    assert!(matches!(reply, WorkerMessage::LeaseRenewResponse(r) if r.accepted));
}

fn send_session_sentinel(stream: &mut TcpStream, corr: u64) {
    write_worker_frame(
        stream,
        &WorkerMessage::CancelResponse(rvisor_protocol::CancelResponse {
            request_id: [0u8; 16],
            attempt: Attempt(0),
            status: rvisor_protocol::CancelStatus::Cancelled,
        }),
        corr,
    )
    .unwrap();
}

#[test]
fn stale_telemetry_queued_before_draining_renewal_does_not_clear_draining() {
    let (diagnostics, _lines) = Diagnostics::channel();
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut shared = test_shared(
        SchedulerState::new(0, LeaderTerm(1), diagnostics),
        LogHandle::embedded_log(log.clone()),
    );

    let (hit_tx, hit_rx) = mpsc::channel::<u64>();
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let release_hook = Arc::clone(&release);
    shared.before_session_decode = Some(Box::new(move |corr| {
        let _ = hit_tx.send(corr);
        if corr == 100 {
            let (lock, cv) = &*release_hook;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cv.wait(open).unwrap();
            }
        }
    }));
    let shared = Arc::new(shared);

    with_join(&shared, "drain-order-worker", |peer, join| {
        // 1. Send non-draining telemetry (corr=100) and wait for the session thread to pause
        //    right before decoding it.
        send_telemetry(peer, &join, 100, false);
        assert_eq!(hit_rx.recv_timeout(LIMIT).unwrap(), 100);

        // 2. Send an authoritative draining renewal (corr=101); the reader thread handles it
        //    immediately ahead of the paused session thread.
        renew_with_draining(peer, &join, 101, true);

        // 3. Release the paused session thread and send a sentinel frame (corr=102) so we know
        //    deterministically that corr=100 has finished applying.
        {
            let (lock, cv) = &*release;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        send_session_sentinel(peer, 102);
        assert_eq!(hit_rx.recv_timeout(LIMIT).unwrap(), 102);

        // 4. The stale non-draining telemetry must NOT have cleared draining in workers,
        //    worker_table, or the shard log summary.
        {
            let state = shared.lock_state();
            assert!(
                state.workers.get(&join.worker_id).unwrap().draining,
                "stale telemetry queued before a draining renewal must not clear worker.draining"
            );
            assert!(
                state
                    .worker_table
                    .row_by_id(join.worker_id)
                    .unwrap()
                    .is_draining(),
                "stale telemetry must not clear worker_table draining"
            );
        }
        let log_worker = log
            .list_workers()
            .into_iter()
            .find(|w| w.worker_id == join.worker_id)
            .expect("worker registered in log");
        assert!(
            log_worker.draining,
            "stale telemetry must not publish draining=false to the log"
        );
    });
}

#[test]
fn stale_draining_telemetry_before_undraining_renewal_does_not_redrain_and_newer_telemetry_applies()
{
    let (diagnostics, _lines) = Diagnostics::channel();
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut shared = test_shared(
        SchedulerState::new(0, LeaderTerm(1), diagnostics),
        LogHandle::embedded_log(log.clone()),
    );

    let (hit_tx, hit_rx) = mpsc::channel::<u64>();
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let release_hook = Arc::clone(&release);
    shared.before_session_decode = Some(Box::new(move |corr| {
        let _ = hit_tx.send(corr);
        if corr == 200 {
            let (lock, cv) = &*release_hook;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cv.wait(open).unwrap();
            }
        }
    }));
    let shared = Arc::new(shared);

    with_join(&shared, "undrain-order-worker", |peer, join| {
        // Start draining via renewal.
        renew_with_draining(peer, &join, 199, true);

        // 1. Send draining=true telemetry (corr=200) and pause session before decoding it.
        send_telemetry(peer, &join, 200, true);
        assert_eq!(hit_rx.recv_timeout(LIMIT).unwrap(), 200);

        // 2. Send authoritative draining=false renewal (corr=201).
        renew_with_draining(peer, &join, 201, false);

        // 3. Release session and synchronize via sentinel (corr=202).
        {
            let (lock, cv) = &*release;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        send_session_sentinel(peer, 202);
        assert_eq!(hit_rx.recv_timeout(LIMIT).unwrap(), 202);

        {
            let state = shared.lock_state();
            assert!(
                !state.workers.get(&join.worker_id).unwrap().draining,
                "stale draining telemetry queued before an undraining renewal must not re-drain"
            );
            assert!(
                !state
                    .worker_table
                    .row_by_id(join.worker_id)
                    .unwrap()
                    .is_draining(),
                "worker_table must remain not draining after stale draining telemetry"
            );
        }

        // 4. A newer telemetry sent AFTER the renewal (corr=203) does update draining normally.
        send_telemetry(peer, &join, 203, true);
        send_session_sentinel(peer, 204);
        assert_eq!(hit_rx.recv_timeout(LIMIT).unwrap(), 203);
        assert_eq!(hit_rx.recv_timeout(LIMIT).unwrap(), 204);
        {
            let state = shared.lock_state();
            assert!(
                state.workers.get(&join.worker_id).unwrap().draining,
                "newer telemetry arriving after the renewal must apply draining=true"
            );
            assert!(
                state
                    .worker_table
                    .row_by_id(join.worker_id)
                    .unwrap()
                    .is_draining()
            );
        }
    });
}
