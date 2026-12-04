use super::*;

#[test]
fn dropped_reports_do_not_delay_an_exit_while_later_frames_are_unread() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, release, wait) = gate();
    let (last, resume, final_frame) = gate();
    Arc::get_mut(&mut shared).unwrap().before_session_decode =
        Some(Box::new(move |corr| match corr {
            32 => wait(),
            52 => final_frame(),
            _ => {}
        }));
    with_held_session(&shared, |peer, join, start| {
        let jobs = placed_jobs(&log, join.worker_id, 2);
        exit_report(peer, 10, jobs[0], join, join.worker_id);
        for i in 0..32 {
            let mut dropped = exited(JobId::new(0, 999), join.lease_term, join.worker_id);
            if i % 2 == 0 {
                dropped.record.worker_id += 1;
            } else {
                dropped.record.reason = ExitReason::Moved;
            }
            write_worker_frame(peer, &WorkerMessage::ExitReport(dropped), 20 + i).unwrap();
        }
        report(peer, 52);
        exit_report(peer, 53, jobs[1], join, join.worker_id);
        renew(peer, join);
        accepted(peer);
        start();
        held.recv_timeout(LIMIT).unwrap();
        exit_ack(peer, 10, jobs[0]);
        assert!(log.query_job(jobs[0]).exit.is_some());
        open_gate(release);
        last.recv_timeout(LIMIT).unwrap();
        open_gate(resume);
        exit_ack(peer, 53, jobs[1]);
    });
}

#[test]
fn a_stop_is_finished_and_acked_before_the_next_decode() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (point, events) = mpsc::channel();
    let decoded = point.clone();
    let (_, release, wait) = gate();
    let state = Arc::get_mut(&mut shared).unwrap();
    state.pipeline_event = Some(Box::new(move |event| match event {
        PipelineEvent::BeforeWait(10) => wait(),
        PipelineEvent::Blocked(1) => {
            let _ = point.send(false);
        }
        _ => {}
    }));
    let (held, resume, pause) = gate();
    state.before_session_decode = Some(Box::new(move |corr| {
        if corr == 20 {
            let _ = decoded.send(true);
            pause();
        }
    }));
    with_worker(&shared, |peer, join| {
        let job = placed_jobs(&log, join.worker_id, 1)[0];
        let stop = stop_report(&shared, &log, &join, job);
        write_worker_frame(peer, &WorkerMessage::ExitReport(stop), 10).unwrap();
        report(peer, 20);
        assert!(
            !events.recv_timeout(LIMIT).unwrap(),
            "read past pending stop"
        );
        open_gate(release);
        held.recv_timeout(LIMIT).unwrap();
        assert!(!shared.lock_state().jobs.contains_key(&job));
        exit_ack(peer, 10, job);
        open_gate(resume);
    });
}

#[test]
fn a_repeat_uses_the_refreshed_term_even_for_a_different_attempt() {
    for first_attempt in [Attempt(1), Attempt(2)] {
        let dir = TempDir::new();
        let (log, mut shared) = durable(&dir);
        let (_, release, wait) = gate();
        let (point, events) = mpsc::channel();
        let decoded = point.clone();
        let state = Arc::get_mut(&mut shared).unwrap();
        state.pipeline_event = Some(Box::new(move |event| match event {
            PipelineEvent::BeforeWait(10) => wait(),
            PipelineEvent::Fenced(_) => {
                let _ = point.send(false);
            }
            _ => {}
        }));
        state.before_session_decode = Some(Box::new(move |corr| {
            if corr == 12 {
                let _ = decoded.send(true);
            }
        }));
        with_worker(&shared, |peer, join| {
            let job = placed_jobs(&log, join.worker_id, 1)[0];
            track_placement(&shared, &log, &join, job);
            log.advance_leader_term(LeaderTerm(2)).unwrap();
            let mut first = exited(job, join.lease_term, join.worker_id);
            first.record.attempt = first_attempt;
            write_worker_frame(peer, &WorkerMessage::ExitReport(first), 10).unwrap();
            exit_report(peer, 11, job, &join, join.worker_id);
            report(peer, 12);
            assert!(
                !events.recv_timeout(LIMIT).unwrap(),
                "prepared a repeat before refresh"
            );
            open_gate(release);
            exit_ack(peer, 11, job);
            assert!(!shared.lock_state().jobs.contains_key(&job));
            assert_eq!(log.query_job(job).exit.unwrap().attempt, Attempt(1));
        });
    }
}

#[test]
fn a_second_exit_is_prepared_after_the_first_evicts_tracking() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    with_held_session(&shared, |peer, join, release| {
        let jobs = placed_jobs(&log, join.worker_id, 2);
        let req = track_placement(&shared, &log, join, jobs[0]);
        let mut stop = exited(jobs[0], join.lease_term, join.worker_id);
        stop.record.reason = ExitReason::Moved;
        stop.result = BlobId::new(req.blob_tag, [0x44; 32]);
        let mut kill = stop;
        kill.record.reason = ExitReason::Killed;
        write_worker_frame(peer, &WorkerMessage::ExitReport(stop), 10).unwrap();
        write_worker_frame(peer, &WorkerMessage::ExitReport(kill), 11).unwrap();
        // The unrelated ack proves the session has passed the rejected kill.
        exit_report(peer, 12, jobs[1], join, join.worker_id);
        renew(peer, join);
        accepted(peer);
        release();
        exit_ack(peer, 10, jobs[0]);
        exit_ack(peer, 12, jobs[1]);
        let job = log.query_job(jobs[0]);
        assert_eq!(job.exit, Some(stop.record));
        assert_eq!(job.last_snapshot, Some(stop.result.digest));
    });
}

#[test]
fn set_aside_replies_reach_live_waiters_in_order_before_ready() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (waiting, release, wait) = gate();
    let (before_ack, enqueue, hold_ack) = gate();
    let (boundary, blocked) = mpsc::channel();
    Arc::get_mut(&mut shared).unwrap().pipeline_event = Some(Box::new(move |event| match event {
        PipelineEvent::BeforeWait(9) => wait(),
        PipelineEvent::Blocked(4) => {
            let _ = boundary.send(());
        }
        PipelineEvent::BeforeAcks(10) => hold_ack(),
        _ => {}
    }));
    with_worker(&shared, |peer, join| {
        let join = &join;
        let jobs = placed_jobs(&log, join.worker_id, 3);
        exit_report(peer, 9, jobs[2], join, join.worker_id);
        waiting.recv_timeout(LIMIT).unwrap();
        track_placement(&shared, &log, join, jobs[0]);
        let req = track_placement(&shared, &log, join, jobs[1]);
        let [first, second] = [20, 21].map(|corr| {
            let slot = ReplySlot::new();
            shared
                .lock_state()
                .pending_terminates
                .insert((join.worker_id, join.lease_term, corr), slot.clone());
            slot
        });
        let deadline = Instant::now() + LIMIT;
        thread::scope(|scope| {
            let pin = second.state.lock().unwrap();
            let first_pin = first.state.lock().unwrap();
            let first_waiter = scope.spawn(|| first.wait_until(deadline, &shared.stop));
            let second_waiter = scope.spawn(|| second.wait_until(deadline, &shared.stop));
            let already_exited = TerminateResponse {
                job_id: jobs[0],
                status: TerminateStatus::AlreadyExited,
            };
            exit_report(peer, 10, jobs[0], join, join.worker_id);
            report(peer, 20);
            write_worker_frame(peer, &WorkerMessage::TerminateResponse(already_exited), 21)
                .unwrap();
            let ready = SpawnReadyEvent {
                request_id: req.request_id,
                job_id: jobs[1],
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                outcome: ReadyOutcome::Ready {
                    control_endpoint: "ready".into(),
                },
            };
            write_worker_frame(peer, &WorkerMessage::SpawnReadyEvent(ready), 22).unwrap();
            blocked
                .recv_timeout(LIMIT)
                .expect("session waiting at the ready boundary");
            open_gate(release);
            exit_ack(peer, 9, jobs[2]);
            before_ack
                .recv_timeout(LIMIT)
                .expect("ack enqueue before first delivery");
            open_gate(enqueue);
            exit_ack(peer, 10, jobs[0]);
            drop(first_pin);
            assert_eq!(first_waiter.join().unwrap(), Some(RESPONSE));
            assert!(!shared.lock_state().jobs.contains_key(&jobs[0]));
            assert!(!log.query_job(jobs[1]).ready);
            drop(pin);
            assert_eq!(second_waiter.join().unwrap(), Some(already_exited));
            assert_eq!(
                log.wait_ready(jobs[1], LIMIT.as_millis() as u64)
                    .control_endpoint,
                "ready"
            );
        });
    });
}

#[test]
fn a_take_still_occupies_the_pipeline_until_its_acks_are_enqueued() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (at_ack, enqueue, pause) = gate();
    let (point, events) = mpsc::channel();
    let decoded = point.clone();
    let state = Arc::get_mut(&mut shared).unwrap();
    state.pipeline_event = Some(Box::new(move |event| match event {
        PipelineEvent::BeforeAcks(10) => pause(),
        PipelineEvent::Blocked(1) => {
            let _ = point.send(false);
        }
        _ => {}
    }));
    state.before_session_decode = Some(Box::new(move |corr| {
        if corr == 20 {
            let _ = decoded.send(true);
        }
    }));
    with_worker(&shared, |peer, join| {
        let job = placed_jobs(&log, join.worker_id, 1)[0];
        exit_report(peer, 10, job, &join, join.worker_id);
        at_ack.recv_timeout(LIMIT).unwrap();
        write_worker_frame(peer, &telemetry(&join, 0), 20).unwrap();
        assert!(
            !events.recv_timeout(LIMIT).unwrap(),
            "decoded before ack enqueue"
        );
        open_gate(enqueue);
        exit_ack(peer, 10, job);
    });
}

fn drain_while_leaving_session(panic_at_decode: bool) {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (waiting, release, wait) = gate();
    let (decoded, passed) = mpsc::channel();
    let state = Arc::get_mut(&mut shared).unwrap();
    state.pipeline_event = Some(Box::new(move |event| {
        if event == PipelineEvent::BeforeWait(10) {
            wait();
        }
    }));
    state.before_session_decode = Some(Box::new(move |corr| {
        if corr == 20 {
            decoded.send(()).unwrap();
            assert!(!panic_at_decode, "injected session panic");
        }
    }));
    let mut jobs = Vec::new();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        with_worker(&shared, |peer, join| {
            jobs = placed_jobs(&log, join.worker_id, 3);
            for (corr, &job) in (10..).zip(&jobs) {
                track_placement(&shared, &log, &join, job);
                exit_report(peer, corr, job, &join, join.worker_id);
            }
            report(peer, 20);
            waiting.recv_timeout(LIMIT).unwrap();
            passed.recv_timeout(LIMIT).unwrap();
            peer.shutdown(Shutdown::Both).unwrap();
            // Retirement happens before the connection thread joins the session.
            let deadline = Instant::now() + LIMIT;
            while shared.lock_state().workers.contains_key(&join.worker_id) {
                assert!(Instant::now() < deadline, "connection has not retired");
                thread::yield_now();
            }
            open_gate(release);
        });
    }));
    assert_eq!(result.is_err(), panic_at_decode);
    assert_eq!(jobs.len(), 3);
    for job in jobs {
        assert!(log.query_job(job).exit.is_some());
        assert!(!shared.lock_state().jobs.contains_key(&job));
    }
}

#[test]
fn eof_drains_submitted_exits_and_evicts_tracking() {
    drain_while_leaving_session(false);
}

#[test]
fn unwinding_session_drains_and_joins_its_finisher() {
    bounded_child(|| drain_while_leaving_session(true));
}

#[test]
fn terminate_job_sends_nothing_for_a_job_whose_exit_is_in_flight() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (_, finish, events) = hold_first_exit(&mut shared, true);
    let (handed_over, resume) = hold_decode(&mut shared, 12);
    with_worker(&shared, |peer, join| {
        let server = caller_server(&shared, peer);
        let jobs = placed_jobs(&log, join.worker_id, 2);
        track_placement(&shared, &log, &join, jobs[0]);
        for (corr, &job) in (10..).zip(&jobs) {
            exit_report(peer, corr, job, &join, join.worker_id);
        }
        report(peer, 12);
        handed_over.recv_timeout(LIMIT).unwrap();
        drive_log(&log, LeaderTerm(1));
        assert!(jobs.iter().all(|&job| log.query_job(job).exit.is_some()));
        thread::scope(|scope| {
            let (done, result) = mpsc::channel();
            let server = &server;
            let job = jobs[0];
            scope.spawn(move || {
                let _ = done.send(server.terminate_job(job, 53, Duration::ZERO));
            });
            let _stop = StopOnDrop(&shared);
            let (finish, resume) = (finish, resume);
            assert_eq!(
                events.recv_timeout(LIMIT).unwrap(),
                PipelineEvent::Fenced(jobs[0])
            );
            open_gate(finish);
            assert_eq!(result.recv_timeout(LIMIT).unwrap().unwrap(), None);
            for (corr, &job) in (10..).zip(&jobs) {
                exit_ack(peer, corr, job);
            }
            let marker = WorkerMessage::TerminateResponse(RESPONSE);
            shared.lock_state().workers[&join.worker_id]
                .outbound
                .enqueue(&marker, 13)
                .unwrap();
            assert_eq!(try_read(peer).unwrap(), (13, marker));
            open_gate(resume);
        });
    });
}

#[test]
fn a_second_sessions_report_waits_for_the_first_sessions_exit_of_the_job() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, release, events) = hold_first_exit(&mut shared, true);
    with_identity(&shared, "returning", |peer, join| {
        let job = placed_jobs(&log, join.worker_id, 1)[0];
        track_placement(&shared, &log, &join, job);
        log.advance_leader_term(LeaderTerm(2)).unwrap();
        exit_report(peer, 10, job, &join, join.worker_id);
        held.recv_timeout(LIMIT).unwrap();
        with_identity(&shared, "returning", |next, rejoin| {
            let release = release;
            assert_eq!(rejoin.worker_id, join.worker_id);
            assert!(rejoin.lease_term > join.lease_term);
            exit_report(next, 11, job, &rejoin, rejoin.worker_id);
            assert_eq!(
                events.recv_timeout(LIMIT).unwrap(),
                PipelineEvent::Fenced(job)
            );
            open_gate(release);
            exit_ack(next, 11, job);
            assert!(!shared.lock_state().jobs.contains_key(&job));
        });
    });
}

#[test]
fn a_repeat_waits_for_the_second_take_after_the_first_has_retired() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (first, resume_a, a) = gate();
    let (second, resume_b, b) = gate();
    let (queued, events) = mpsc::channel();
    Arc::get_mut(&mut shared).unwrap().pipeline_event = Some(Box::new(move |event| match event {
        PipelineEvent::BeforeWait(10) => a(),
        PipelineEvent::BeforeWait(11) => b(),
        PipelineEvent::Fenced(job) => {
            let _ = queued.send(job);
        }
        _ => {}
    }));
    let (marker, resume_marker) = hold_decode(&mut shared, 12);
    with_worker(&shared, |peer, join| {
        let jobs = placed_jobs(&log, join.worker_id, 2);
        exit_report(peer, 10, jobs[0], &join, join.worker_id);
        first.recv_timeout(LIMIT).unwrap();
        exit_report(peer, 11, jobs[1], &join, join.worker_id);
        report(peer, 12);
        marker.recv_timeout(LIMIT).unwrap();
        open_gate(resume_a);
        second.recv_timeout(LIMIT).unwrap();
        exit_report(peer, 13, jobs[1], &join, join.worker_id);
        open_gate(resume_marker);
        assert_eq!(events.recv_timeout(LIMIT).unwrap(), jobs[1]);
        open_gate(resume_b);
        for (corr, job) in [(10, jobs[0]), (11, jobs[1]), (13, jobs[1])] {
            exit_ack(peer, corr, job);
        }
    });
}

#[test]
fn a_handed_over_reply_belongs_to_the_receiving_sessions_lease() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (_, release, _) = hold_first_exit(&mut shared, true);
    let (queued, next_decode) = hold_decode(&mut shared, 12);
    with_identity(&shared, "returning", |peer, join| {
        let jobs = placed_jobs(&log, join.worker_id, 2);
        exit_report(peer, 10, jobs[0], &join, join.worker_id);
        report(peer, 11);
        // This frame proves the reply was handed over before rejoin.
        exit_report(peer, 12, jobs[1], &join, join.worker_id);
        queued.recv_timeout(LIMIT).unwrap();
        with_identity(&shared, "returning", |next, rejoin| {
            let (release, next_decode) = (release, next_decode);
            let newer = ReplySlot::new();
            let old = ReplySlot::new();
            {
                let mut state = shared.lock_state();
                for (lease, slot) in [(join.lease_term, &old), (rejoin.lease_term, &newer)] {
                    state
                        .pending_terminates
                        .insert((join.worker_id, lease, 11), slot.clone());
                }
            }
            open_gate(release);
            assert_eq!(
                old.wait_until(Instant::now() + LIMIT, &shared.stop),
                Some(RESPONSE)
            );
            assert!(newer.state.lock().unwrap().value.is_none());
            let actual = TerminateResponse {
                status: TerminateStatus::AlreadyExited,
                ..RESPONSE
            };
            write_worker_frame(next, &WorkerMessage::TerminateResponse(actual), 11).unwrap();
            assert_eq!(
                newer.wait_until(Instant::now() + LIMIT, &shared.stop),
                Some(actual)
            );
            open_gate(next_decode);
        });
    });
}

#[test]
fn a_job_leaves_the_fence_when_its_pipeline_dies() {
    bounded_child(|| {
        let dir = TempDir::new();
        let (log, mut shared) = durable(&dir);
        let (taken, release, wait) = gate();
        let (seen, events) = mpsc::channel();
        Arc::get_mut(&mut shared).unwrap().pipeline_event =
            Some(Box::new(move |event| match event {
                PipelineEvent::BeforeWait(10) => {
                    wait();
                    panic!("injected finisher panic");
                }
                PipelineEvent::Fenced(job) => {
                    let _ = seen.send(job);
                }
                _ => {}
            }));
        let mut released = false;
        let mut eof = false;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_worker(&shared, |peer, join| {
                let jobs = placed_jobs(&log, join.worker_id, 2);
                exit_report(peer, 10, jobs[0], &join, join.worker_id);
                taken.recv_timeout(LIMIT).unwrap();
                exit_report(peer, 11, jobs[1], &join, join.worker_id);
                exit_report(peer, 12, jobs[1], &join, join.worker_id);
                assert_eq!(events.recv_timeout(LIMIT).unwrap(), jobs[1]);
                thread::scope(|scope| {
                    let waiter = scope.spawn(|| {
                        let state = shared.after_exit(shared.lock_state(), jobs[0]);
                        !state.exits_in_flight.contains(&jobs[0]) && !state.shutdown
                    });
                    let release = release;
                    let deadline = Instant::now() + LIMIT;
                    while events
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                        .unwrap()
                        != jobs[0]
                    {}
                    open_gate(release);
                    released = waiter.join().unwrap();
                });
                eof = peer.read(&mut [0]).unwrap() == 0;
            });
        }));
        assert!(result.is_err());
        assert!(released && eof);
        assert!(shared.lock_state().exits_in_flight.is_empty());
    });
}

#[test]
fn a_failed_finisher_start_closes_the_connection_and_retires_the_worker() {
    let (diagnostics, lines) = Diagnostics::channel();
    let mut shared = test_shared(
        SchedulerState::new(0, LeaderTerm(1), diagnostics),
        LogHandle::embedded_log(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
    );
    shared.fail_finisher_start = true;
    let shared = Arc::new(shared);
    with_join(&shared, "", |peer, join| {
        let line = lines.recv_timeout(LIMIT).unwrap().unwrap();
        assert!(line.contains("cannot start exit finisher"));
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        let _ = write_worker_frame(
            peer,
            &WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
                worker_id: join.worker_id,
                current_lease_term: join.lease_term,
                draining: false,
                drain_until_ms: 0,
            }),
            2,
        );
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    });
    assert!(shared.lock_state().workers.is_empty());
}
