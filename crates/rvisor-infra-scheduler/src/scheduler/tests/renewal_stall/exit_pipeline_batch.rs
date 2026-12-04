use super::*;

#[test]
fn repeated_and_foreign_exits_among_replies_receive_only_the_eligible_acks() {
    with_placed_jobs(3, |peer, join, log, jobs, release| {
        // Three exits and a repeat of the first, with terminate replies between them and one
        // exit that names another worker.
        exit_report(peer, 10, jobs[0], join, join.worker_id);
        report(peer, 2);
        exit_report(peer, 11, jobs[1], join, join.worker_id);
        exit_report(peer, 12, jobs[0], join, join.worker_id);
        exit_report(peer, 13, jobs[2], join, join.worker_id + 1);
        report(peer, 3);
        exit_report(peer, 14, jobs[2], join, join.worker_id);
        // A renewal is answered by the reader once it has read everything before it.
        renew(peer, join);
        accepted(peer);
        release();
        for (corr, job_id) in [(10, jobs[0]), (11, jobs[1]), (12, jobs[0]), (14, jobs[2])] {
            exit_ack(peer, corr, job_id);
        }
        for &job_id in jobs {
            assert!(log.query_job(job_id).exit.is_some());
        }
    });
}

#[test]
fn the_acks_of_one_batch_are_one_entry_of_the_outbound_queue() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    let jobs = placed_jobs(&log, 7, crate::wire::MAX_OUTBOUND_FRAMES as u16 + 1);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (stream, _) = listener.accept().unwrap();
    let (outbound, writer) = WorkerOutbound::spawn(stream, PROTOCOL_VERSION).unwrap();
    // The writer is in a write the peer does not drain, so nothing leaves the queue.
    let stall = 16 << 20;
    outbound.enqueue_raw(vec![0; stall]);
    peer.set_read_timeout(Some(LIMIT)).unwrap();
    peer.read_exact(&mut [0]).unwrap();

    // Leave exactly two slots: one for this take and one for the final sentinel.
    let filler = WorkerMessage::TerminateResponse(RESPONSE);
    let fillers = crate::wire::MAX_OUTBOUND_FRAMES - 2;
    for _ in 0..fillers {
        outbound.enqueue(&filler, 8).unwrap();
    }
    // A reply nobody waits for before each exit: every ack is enqueued by a call of its own.
    let mut reports = (10..)
        .zip(&jobs)
        .flat_map(|(corr, &job_id)| {
            let rec = exited(job_id, LeaseTerm(1), 7).record;
            let flight = submit_exit(&shared, &mut shared.lock_state(), job_id);
            [
                SessionItem::Reply(corr, RESPONSE),
                SessionItem::Exit(corr, rec, flight.write(rec, None), flight),
            ]
        })
        .collect();
    finish_session_items(&shared, &outbound, 7, LeaseTerm(1), &mut reports);
    // One more ack than the queue holds frames did not close it as a stalled worker's.
    let last = WorkerMessage::ExitAck {
        job_id: JobId::new(9, 9),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
    };
    outbound.enqueue(&last, 9).unwrap();

    std::io::copy(&mut (&peer).take(stall as u64 - 1), &mut std::io::sink()).unwrap();
    for _ in 0..fillers {
        assert_eq!(try_read(&mut peer).unwrap(), (8, filler.clone()));
    }
    for (corr, &job_id) in (10..).zip(&jobs) {
        exit_ack(&mut peer, corr, job_id);
    }
    assert_eq!(try_read(&mut peer).unwrap(), (9, last));
    outbound.shutdown();
    writer.join().unwrap();
}

#[test]
fn held_exits_share_one_sync_and_serial_exits_each_sync() {
    for serial in [false, true] {
        let dir = TempDir::new();
        let (log, mut shared) = durable(&dir);
        let (_, release, wait) = gate();
        let (blocked, blocking) = mpsc::channel();
        let state = Arc::get_mut(&mut shared).unwrap();
        state.serial_exits.store(serial, Ordering::Release);
        state.pipeline_event = Some(Box::new(move |event| match event {
            PipelineEvent::BeforeWait(10) => wait(),
            PipelineEvent::Blocked(n) => {
                let _ = blocked.send(n);
            }
            _ => {}
        }));
        with_worker(&shared, move |peer, join| {
            let jobs = placed_jobs(&log, join.worker_id, 4);
            let before = log.wal_sync_count();
            for (corr, &job) in (10..).zip(&jobs) {
                exit_report(peer, corr, job, &join, join.worker_id);
            }
            write_worker_frame(peer, &telemetry(&join, 0), 20).unwrap();
            assert_eq!(
                blocking.recv_timeout(LIMIT).unwrap(),
                if serial { 1 } else { 4 }
            );
            release.send(()).unwrap();
            for (corr, &job) in (10..).zip(&jobs) {
                exit_ack(peer, corr, job);
            }
            assert_eq!(log.wal_sync_count() - before, if serial { 4 } else { 1 });
        });
    }
}

#[test]
fn the_cap_counts_the_finishers_take_and_queued_replies() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (_, release, wait) = gate();
    let (progress, events) = mpsc::channel();
    let decoded = progress.clone();
    let state = Arc::get_mut(&mut shared).unwrap();
    state.before_session_decode = Some(Box::new(move |corr| {
        if corr == 100 {
            let _ = decoded.send(false);
        }
    }));
    state.pipeline_event = Some(Box::new(move |event| match event {
        PipelineEvent::BeforeWait(10) => wait(),
        PipelineEvent::Blocked(MAX_EXIT_BATCH) => {
            let _ = progress.send(true);
        }
        _ => {}
    }));
    with_worker(&shared, move |peer, join| {
        let jobs = placed_jobs(&log, join.worker_id, MAX_EXIT_BATCH as u16);
        exit_report(peer, 10, jobs[0], &join, join.worker_id);
        report(peer, 2);
        for (corr, &job) in (11..).zip(&jobs[1..jobs.len() - 1]) {
            exit_report(peer, corr, job, &join, join.worker_id);
        }
        let last = *jobs.last().unwrap();
        exit_report(peer, 100, last, &join, join.worker_id);
        assert!(events.recv_timeout(LIMIT).unwrap(), "decoded past the cap");
        release.send(()).unwrap();
        for (corr, &job) in (10..).zip(&jobs[..jobs.len() - 1]) {
            exit_ack(peer, corr, job);
        }
        exit_ack(peer, 100, last);
    });
}

/// The reviewer's probe of #2488: a terminate reply whose delivery blocks must not hold back
/// an exit read before it.
#[test]
fn an_exit_is_recorded_before_a_terminate_reply_read_after_it_is_delivered() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    with_held_session(&shared, |peer, join, release| {
        let job_id = placed_jobs(&log, join.worker_id, 1)[0];
        let second = ReplySlot::new();
        shared
            .lock_state()
            .pending_terminates
            .insert((join.worker_id, join.lease_term, 2), second.clone());
        let undelivered = second.state.lock().unwrap();
        exit_report(peer, 10, job_id, join, join.worker_id);
        report(peer, 2);
        renew(peer, join);
        accepted(peer);
        release();
        exit_ack(peer, 10, job_id);
        assert!(log.query_job(job_id).exit.is_some());
        assert!(undelivered.value.is_none());
        drop(undelivered);
        let reply = second.wait_until(Instant::now() + LIMIT, &shared.stop);
        assert_eq!(reply, Some(RESPONSE));
    });
}

#[test]
fn an_admission_or_a_ready_event_is_handled_after_the_exits_read_before_it() {
    with_placed_jobs(3, |peer, join, log, jobs, release| {
        let other = JobId::new(9, 9);
        let admitted = WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: [0; 16],
            job_id: other,
            attempt: Attempt(1),
            decision: AdmitDecision::Admitted,
        });
        let ready = WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: [0; 16],
            job_id: other,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            outcome: ReadyOutcome::Ready {
                control_endpoint: String::new(),
            },
        });
        exit_report(peer, 10, jobs[0], join, join.worker_id);
        write_worker_frame(peer, &admitted, 2).unwrap();
        exit_report(peer, 11, jobs[1], join, join.worker_id);
        write_worker_frame(peer, &ready, 3).unwrap();
        exit_report(peer, 12, jobs[2], join, join.worker_id);
        renew(peer, join);
        accepted(peer);
        let syncs = log.wal_sync_count();
        release();
        for (corr, &job_id) in (10..).zip(jobs) {
            exit_ack(peer, corr, job_id);
        }
        assert_eq!(log.wal_sync_count() - syncs, 3);
    });
}

#[test]
fn a_ready_event_read_after_its_own_jobs_exit_does_not_mark_the_exited_job_ready() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    with_held_session(&shared, |peer, join, release| {
        let jobs = placed_jobs(&log, join.worker_id, 2);
        let job_id = jobs[0];
        let sentinel_job = jobs[1];
        let request = track_placement(&shared, &log, join, job_id);
        let ready = WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: request.request_id,
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///late-ready".into(),
            },
        });
        // Queue job 0's exit ahead of a stale ready event for the same tracked job, followed
        // by job 1's exit as a strict FIFO session-thread barrier: receiving job 1's ExitAck
        // deterministically proves the session thread already handled job 0's ready event.
        exit_report(peer, 10, job_id, join, join.worker_id);
        write_worker_frame(peer, &ready, 11).unwrap();
        exit_report(peer, 12, sentinel_job, join, join.worker_id);
        renew(peer, join);
        accepted(peer);

        release();
        exit_ack(peer, 10, job_id);
        exit_ack(peer, 12, sentinel_job);

        let status = log.wait_ready(job_id, 5_000);
        assert!(
            status.exit.is_some(),
            "exit must be durably recorded: {status:?}"
        );
        assert!(
            !status.ready,
            "a ready event following the job's exit must not mark the exited job ready: {status:?}"
        );
        assert!(
            status.control_endpoint.is_empty(),
            "a ready event following the job's exit must not record a control_endpoint: {status:?}"
        );
    });
}

/// A worker that reports an attempt's exit and then refuses the same attempt: the exit is
/// the record, whatever the refusal would have written.
#[test]
fn a_refusal_read_after_a_jobs_exit_does_not_replace_the_exit() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    with_held_session(&shared, |peer, join, release| {
        let job_id = placed_jobs(&log, join.worker_id, 1)[0];
        let request = track_placement(&shared, &log, join, job_id);
        let mut report = exited(job_id, join.lease_term, join.worker_id);
        report.record.exit_code = 37;
        write_worker_frame(peer, &WorkerMessage::ExitReport(report), 10).unwrap();
        let refusal = SpawnAdmitReply {
            request_id: request.request_id,
            job_id,
            attempt: Attempt(1),
            decision: AdmitDecision::Refused(RefusalReason::Tombstoned),
        };
        write_worker_frame(peer, &WorkerMessage::SpawnAdmitReply(refusal), 11).unwrap();
        renew(peer, join);
        accepted(peer);
        release();
        exit_ack(peer, 10, job_id);
        let exit = log.query_job(job_id).exit.unwrap();
        assert_eq!((exit.reason, exit.exit_code), (ExitReason::Exited, 37));
        assert_eq!(
            (exit.worker_id, exit.attempt, exit.epoch),
            (join.worker_id, Attempt(1), PlacementEpoch(1))
        );
    });
}

#[test]
fn the_poller_reads_other_creates_and_revisits_a_job_after_its_exit_finishes() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    let [first, second] = [1, 2].map(|id| {
        let mut req = sample_create_request(JobKind::Sandbox);
        req.request_id = [id; 16];
        log.append_create(Some(LeaderTerm(1)), req, 100)
            .unwrap()
            .job_id
    });
    let rec = exited(first, LeaseTerm(1), 7).record;
    let flight = submit_exit(&shared, &mut shared.lock_state(), first);
    let write = flight.write(rec, None);
    thread::scope(|scope| {
        scope.spawn(|| run_log_poller(shared.clone()));
        let _stop = StopOnDrop(&shared);
        let wait = |id| {
            let (state, _) = shared
                .placement_cv
                .wait_timeout_while(shared.lock_state(), LIMIT, |s| !s.jobs.contains_key(&id))
                .unwrap();
            assert!(state.jobs.contains_key(&id));
            state
        };
        assert!(!wait(second).jobs.contains_key(&first));
        let answer = write.wait();
        finish_exit(flight, rec, answer, None);
        drop(wait(first));
    });
}

#[test]
fn a_stop_recorded_by_the_api_survives_a_stale_report_and_the_pollers_retry() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (_, finish, events) = hold_first_exit(&mut shared, true);
    let (handed_over, resume) = hold_decode(&mut shared, 12);
    let stop = with_worker(&shared, |peer, join| {
        let jobs = placed_jobs(&log, join.worker_id, 2);
        let job = jobs[0];
        let stop = stop_report(&shared, &log, &join, job);
        log.append_exit_with_result(LeaderTerm(1), stop.record, Some(stop.result))
            .unwrap();
        queue_due_kill(&shared, &log, peer, job);
        let mut stale = exited(job, join.lease_term, join.worker_id);
        stale.record.attempt = Attempt(2);
        write_worker_frame(peer, &WorkerMessage::ExitReport(stale), 10).unwrap();
        exit_report(peer, 11, jobs[1], &join, join.worker_id);
        report(peer, 12);
        handed_over.recv_timeout(LIMIT).unwrap();
        drive_log(&log, LeaderTerm(2));
        assert!(log.query_job(jobs[1]).exit.is_some());
        retry_pending_exits(&shared);
        assert_eq!(
            events.recv_timeout(LIMIT).unwrap(),
            PipelineEvent::Skipped(job)
        );
        assert!(
            shared
                .lock_state()
                .pending_exits
                .contains_key(&(job, PlacementEpoch(1)))
        );
        open_gate(finish);
        let ack = WorkerMessage::ExitAck {
            job_id: job,
            attempt: Attempt(2),
            epoch: PlacementEpoch(1),
        };
        assert_eq!(try_read(peer).unwrap(), (10, ack));
        exit_ack(peer, 11, jobs[1]);
        assert!(shared.lock_state().pending_exits.is_empty());
        open_gate(resume);
        stop
    });
    drop((log, shared));
    assert_reopened_stop(&dir, stop);
}

#[test]
fn a_due_refusal_retry_cannot_replace_the_stop_before_a_later_logged_exit() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, release) = hold_decode(&mut shared, 604);
    let stop = with_worker(&shared, |peer, join| {
        let jobs = placed_jobs(&log, join.worker_id, 2);
        let stop = stop_report(&shared, &log, &join, jobs[0]);
        queue_due_kill(&shared, &log, peer, jobs[0]);
        write_worker_frame(peer, &WorkerMessage::ExitReport(stop), 601).unwrap();
        exit_report(peer, 603, jobs[1], &join, join.worker_id);
        report(peer, 604);
        held.recv_timeout(LIMIT).unwrap();
        let deadline = Instant::now() + LIMIT;
        while log.query_job(jobs[1]).exit.is_none() {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        assert_eq!(log.query_job(jobs[0]).exit, Some(stop.record));
        retry_pending_exits(&shared);
        exit_ack(peer, 601, jobs[0]);
        exit_ack(peer, 603, jobs[1]);
        open_gate(release);
        stop
    });
    drop((log, shared));
    assert_reopened_stop(&dir, stop);
}

#[test]
fn rejoining_after_a_stop_and_a_later_exit_only_acks_the_sentinel() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, release) = hold_decode(&mut shared, 812);
    let stop = with_identity(&shared, "returning-worker", |peer, join| {
        let jobs = placed_jobs(&log, join.worker_id, 3);
        let stop = stop_report(&shared, &log, &join, jobs[0]);
        write_worker_frame(peer, &WorkerMessage::ExitReport(stop), 810).unwrap();
        exit_report(peer, 811, jobs[1], &join, join.worker_id);
        report(peer, 812);
        held.recv_timeout(LIMIT).unwrap();
        exit_ack(peer, 810, jobs[0]);
        exit_ack(peer, 811, jobs[1]);
        assert_eq!(log.query_job(jobs[0]).exit, Some(stop.record));
        assert!(log.query_job(jobs[1]).exit.is_some());
        with_identity(&shared, "returning-worker", |next, rejoin| {
            assert_eq!(join.worker_id, rejoin.worker_id);
            assert!(rejoin.lease_term > join.lease_term);
            let mut kill = stop;
            kill.lease_term = rejoin.lease_term;
            kill.record.reason = ExitReason::Killed;
            kill.record.exit_code = 94;
            write_worker_frame(next, &WorkerMessage::ExitReport(kill), 813).unwrap();
            exit_report(next, 814, jobs[2], &rejoin, rejoin.worker_id);
            exit_ack(next, 814, jobs[2]);
        });
        open_gate(release);
        stop
    });
    drop((log, shared));
    assert_reopened_stop(&dir, stop);
}
