use super::*;

#[test]
fn a_submitted_exit_fences_expiry_before_the_next_decode() {
    cancel_at_expiry(false);
}

#[test]
fn a_cancel_at_its_leases_end_waits_for_an_exit_in_flight() {
    cancel_at_expiry(true);
}

fn cancel_at_expiry(before_finish: bool) {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (at_decode, resume) = hold_decode(&mut shared, 20);
    let (_, finish, fenced) = hold_first_exit(&mut shared, before_finish);
    let (_, expire, wait) = gate();
    Arc::get_mut(&mut shared).unwrap().cancel_wait_deadline = Some(Box::new(move |_deadline| {
        wait();
        Instant::now()
    }));
    with_worker(&shared, |peer, join| {
        with_worker(&shared, |other_peer, other| {
            let server = caller_server(&shared, peer);
            let job = placed_jobs(&log, join.worker_id, 1)[0];
            track_placement(&shared, &log, &join, job);
            let mut exit = exited(job, join.lease_term, join.worker_id);
            exit.record.exit_code = 47;
            exit.record.cpu_usec_total = 859;
            exit.record.mem_byte_ms_total = 6621;
            let lease = (join.worker_id, join.lease_term);
            shared
                .lock_state()
                .session_leases
                .insert(lease, Instant::now() + Duration::from_secs(3600));
            let slot = ReplySlot::new();
            shared
                .lock_state()
                .pending_terminates
                .insert((join.worker_id, join.lease_term, 20), slot.clone());
            thread::scope(|scope| {
                let (done, result) = mpsc::channel();
                let server = &server;
                scope.spawn(move || {
                    let _ = done.send(server.cancel_placement(job, LIMIT).unwrap());
                });
                let _stop = StopOnDrop(&shared);
                let (expire, resume, finish) = (expire, resume, finish);
                assert!(matches!(
                    try_read(peer).unwrap().1,
                    WorkerMessage::CancelRequest(_)
                ));
                write_worker_frame(peer, &WorkerMessage::ExitReport(exit), 10).unwrap();
                report(peer, 20);
                write_worker_frame(peer, &telemetry(&join, 750_000), 21).unwrap();
                at_decode.recv_timeout(LIMIT).unwrap();
                if before_finish {
                    drive_log(&log, LeaderTerm(1));
                    shared
                        .lock_state()
                        .session_leases
                        .insert(lease, Instant::now());
                    open_gate(expire);
                    assert_eq!(
                        fenced.recv_timeout(LIMIT).unwrap(),
                        PipelineEvent::Fenced(job)
                    );
                    open_gate(finish);
                } else {
                    let (mut state, _) = shared
                        .commit_cv
                        .wait_timeout_while(shared.lock_state(), LIMIT, |s| {
                            s.jobs.contains_key(&job)
                        })
                        .unwrap();
                    assert!(!state.jobs.contains_key(&job));
                    state.session_leases.insert(lease, Instant::now());
                    drop(state);
                    open_gate(expire);
                }
                assert_eq!(log.query_job(job).exit, Some(exit.record));
                assert_eq!(
                    result.recv_timeout(LIMIT).unwrap(),
                    CancelPlacementOutcome::NotPlaced
                );
                let (dispatches, _, _) = shared.lock_state().prepare_dispatches(
                    &shared.plugin_host,
                    None,
                    &shared.hook_chain_evals,
                    &shared.unsupported_kind_refusals,
                    1,
                    Instant::now(),
                );
                assert!(dispatches.is_empty());
                let marker = WorkerMessage::TerminateResponse(RESPONSE);
                shared.lock_state().workers[&other.worker_id]
                    .outbound
                    .enqueue(&marker, 22)
                    .unwrap();
                assert_eq!(try_read(other_peer).unwrap(), (22, marker));
                exit_ack(peer, 10, job);
                resume.send(()).unwrap();
                assert_eq!(
                    slot.wait_until(Instant::now() + LIMIT, &shared.stop),
                    Some(RESPONSE)
                );
            });
        });
    });
}

#[test]
fn an_exit_report_is_recorded_before_the_telemetry_read_after_it() {
    with_placed_jobs(2, |peer, join, log, jobs, release| {
        exit_report(peer, 10, jobs[0], join, join.worker_id);
        write_worker_frame(peer, &telemetry(join, 0), 2).unwrap();
        exit_report(peer, 11, jobs[1], join, join.worker_id);
        renew(peer, join);
        accepted(peer);
        let syncs = log.wal_sync_count();
        release();
        exit_ack(peer, 10, jobs[0]);
        exit_ack(peer, 11, jobs[1]);
        assert_eq!(log.wal_sync_count() - syncs, 2);
    });
}

#[test]
fn backlog_waits_under_a_second_each_are_reported_once_they_add_up_to_one() {
    let short = SLOW_RENEWAL_PATH * 6 / 10;
    let mut sum = BacklogWait::default();
    sum.add(short);
    assert_eq!(sum.take(), None);
    // The renewal above started the sum again.
    sum.add(short);
    assert_eq!(sum.take(), None);
    sum.add(short);
    sum.add(short);
    assert_eq!(sum.take(), Some((2, short * 2)));
    assert_eq!(sum.take(), None);
}

#[test]
fn session_backlog_waits_add_up_ahead_of_a_renewal() {
    let (shared, lines, starts) = fixture(|_| {});
    with_worker(&shared, |peer, join| {
        starts.recv_timeout(LIMIT).unwrap();
        // The session blocks delivering to a pinned waiter: at frame 1, and again at frame 3.
        let waiters = [1, 3].map(|corr| {
            let slot = ReplySlot::new();
            shared
                .lock_state()
                .pending_terminates
                .insert((join.worker_id, join.lease_term, corr), slot.clone());
            slot
        });
        let pins = waiters.each_ref().map(|slot| slot.state.lock().unwrap());
        report(peer, 1);
        let deadline = Instant::now() + LIMIT;
        while Arc::strong_count(&waiters[0]) != 3 {
            assert!(
                Instant::now() < deadline,
                "session did not reach first waiter"
            );
            thread::yield_now();
        }
        // Frames 2.. fill the backlog; the reader blocks on the first that finds it full, and
        // again two frames after the session has moved on to frame 3.
        for corr in 2..=full_backlog(&shared) + 8 {
            report(peer, corr);
        }
        renew(peer, &join);
        // Two waits of the reader, a second and more together.
        for pin in pins {
            starts.recv_timeout(LIMIT).expect("reader blocked");
            thread::sleep(SLOW_RENEWAL_PATH * 6 / 10);
            drop(pin);
        }
        accepted(peer);
        let prefix = format!(
            "rvisor-infra-scheduler: worker {}: a lease renewal was read after ",
            join.worker_id
        );
        let line = loop {
            let line = lines.recv_timeout(LIMIT).unwrap().unwrap();
            if line.starts_with(&prefix) {
                break line;
            }
        };
        let (frames, rest) = line[prefix.len()..]
            .split_once(" frames ahead of it waited ")
            .unwrap();
        assert!(frames.parse::<u64>().unwrap() >= 2, "{line}");
        duration_field(
            rest.strip_suffix(" in all for room in its full session backlog of 16777216 bytes")
                .unwrap(),
        );
    });
}

#[test]
fn slow_empty_placement_pass_waits_and_records_the_return_before_reporting() {
    let (reported, records) = mpsc::channel();
    let (shared, lines, _) = fixture(move |shared| {
        let state = shared
            .state
            .try_lock()
            .expect("state held at placement diagnostic");
        reported.send(state.taken).unwrap();
    });
    let (observe, events) = mpsc::channel();
    let (_resume, pause) = mpsc::channel();
    {
        let mut state = shared.lock_state();
        state.placement_events = Some(observe);
        state.pause_dispatches = Some(pause);
    }
    let started = Instant::now();
    let placer = thread::spawn({
        let shared = shared.clone();
        move || run_placement_loop(shared)
    });
    let line = lines.recv_timeout(LIMIT);
    let first = events.recv_timeout(LIMIT);
    let second = events.recv_timeout(LIMIT);
    let next = events.recv_timeout(LIMIT);
    stop_shared(&shared);
    placer.join().unwrap();
    assert!(matches!(first.unwrap(), PlacementEvent::Pass));
    let PlacementEvent::WaitReturned(acquired, timed_out) = second.unwrap() else {
        panic!("another placement pass before the idle wait returned");
    };
    if timed_out {
        assert!(acquired.0 - started >= SLOW_RENEWAL_PATH + Duration::from_millis(200));
    }
    assert!(matches!(next.unwrap(), PlacementEvent::Pass));
    assert_eq!(
        records.recv_timeout(LIMIT).unwrap(),
        acquired,
        "diagnostic did not observe the condition-variable return's acquisition"
    );
    let line = line.unwrap().unwrap();
    let held = line
        .strip_prefix("rvisor-infra-scheduler: a placement pass held the scheduler's state for ")
        .unwrap()
        .strip_suffix(" (0 dispatches, 0 jobs pending)")
        .unwrap();
    duration_field(held);
}

#[test]
fn earliest_pending_exit_retry_skips_jobs_with_exits_in_flight() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    let job = placed_jobs(&log, 1, 1)[0];
    let rec = exited(job, LeaseTerm(1), 1).record;
    let (flight, before, during) = {
        let mut state = shared.lock_state();
        state.enqueue_pending_exit(rec, None, true, Instant::now());
        let before = state.earliest_pending_exit_retry();
        let flight = submit_exit(&shared, &mut state, job);
        let during = state.earliest_pending_exit_retry();
        (flight, before, during)
    };
    assert!(before.is_some());
    assert!(during.is_none());
    drop(flight);
    assert!(shared.lock_state().earliest_pending_exit_retry().is_some());
}

#[test]
fn prepare_dispatches_skips_pending_jobs_with_exits_in_flight() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    with_worker(&shared, |_peer, _join| {
        let mut req = sample_create_request(JobKind::Sandbox);
        req.request_id = [0x51; 16];
        let created = log.append_create(Some(LeaderTerm(1)), req, 100).unwrap();
        let job = created.job_id;
        let (flight, dispatches, timed_out, still_queued) = {
            let mut state = shared.lock_state();
            state.jobs.insert(
                job,
                TrackedJob {
                    create_log_index: created.log_index,
                    request: req,
                    next_attempt: 1,
                    next_epoch: PlacementEpoch(1),
                    excluded_workers: HashMap::new(),
                    all_excluded_since: None,
                    last_committed_placement: None,
                    phase: JobPhase::Pending,
                    queued: false,
                    exiting: false,
                    retry_after: None,
                    consecutive_failures: 0,
                    active_placement: None,
                    batch_promote_at: None,
                    gpu_exact_class: None,
                    vivid_snapshot_view: None,
                },
            );
            state.enqueue_pending_back(job);
            let flight = submit_exit(&shared, &mut state, job);
            let (dispatches, _, timed_out) = state.prepare_dispatches(
                &shared.plugin_host,
                None,
                &shared.hook_chain_evals,
                &shared.unsupported_kind_refusals,
                1,
                Instant::now(),
            );
            let still_queued = state.pending_queue.contains(&job);
            (flight, dispatches, timed_out, still_queued)
        };
        assert!(dispatches.is_empty());
        assert!(timed_out.is_empty());
        assert!(still_queued);
        drop(flight);
        let (dispatches, _, _) = shared.lock_state().prepare_dispatches(
            &shared.plugin_host,
            None,
            &shared.hook_chain_evals,
            &shared.unsupported_kind_refusals,
            1,
            Instant::now(),
        );
        assert_eq!(dispatches.len(), 1);
        assert_eq!(dispatches[0].job_id, job);
    });
}

#[test]
fn batch_fill_skips_batch_jobs_with_exits_in_flight() {
    let dir = TempDir::new();
    let (log, shared) = durable(&dir);
    with_worker(&shared, |_peer, _join| {
        let mut req = sample_create_request(JobKind::Sandbox);
        req.request_id = [0x52; 16];
        req.flags = rvisor_protocol::CreateFlags::new(
            rvisor_protocol::CreateMode::Create,
            JobTier::Batch,
            rvisor_protocol::PreemptionOutcome::Move,
            false,
        );
        req.batch_start_deadline_unix_ms = unix_now_ms() + 3_600_000;
        let created = log.append_create(Some(LeaderTerm(1)), req, 100).unwrap();
        let job = created.job_id;
        let (flight, fill) = {
            let mut state = shared.lock_state();
            state.jobs.insert(
                job,
                TrackedJob {
                    create_log_index: created.log_index,
                    request: req,
                    next_attempt: 1,
                    next_epoch: PlacementEpoch(1),
                    excluded_workers: HashMap::new(),
                    all_excluded_since: None,
                    last_committed_placement: None,
                    phase: JobPhase::Pending,
                    queued: false,
                    exiting: false,
                    retry_after: None,
                    consecutive_failures: 0,
                    active_placement: None,
                    batch_promote_at: Some(Instant::now() + Duration::from_secs(3600)),
                    gpu_exact_class: None,
                    vivid_snapshot_view: None,
                },
            );
            state.enqueue_pending_back(job);
            let flight = submit_exit(&shared, &mut state, job);
            let fill = state.batch_fill_candidates(1, Instant::now());
            (flight, fill)
        };
        assert!(fill.is_empty());
        drop(flight);
        let fill = shared.lock_state().batch_fill_candidates(1, Instant::now());
        assert_eq!(fill.len(), 1);
        assert_eq!(fill[0].job_id, job);
    });
}

#[test]
fn reconcile_worker_jobs_waits_for_prior_sessions_exits_in_flight() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, finish, events) = hold_first_exit(&mut shared, true);
    with_identity(&shared, "reconcile-worker", |peer, join| {
        let job = placed_jobs(&log, join.worker_id, 1)[0];
        track_placement(&shared, &log, &join, job);
        exit_report(peer, 10, job, &join, join.worker_id);
        held.recv_timeout(LIMIT).unwrap();
        with_identity(&shared, "reconcile-worker", |_next, rejoin| {
            let server = caller_server(&shared, peer);
            assert_eq!(rejoin.worker_id, join.worker_id);
            assert!(rejoin.lease_term > join.lease_term);
            thread::scope(|scope| {
                let (done, count) = mpsc::channel();
                let server = &server;
                scope.spawn(move || {
                    let _ = done.send(server.reconcile_worker_jobs(
                        rejoin.worker_id,
                        rejoin.lease_term,
                        &[],
                    ));
                });
                let _stop = StopOnDrop(&shared);
                let finish = finish;
                assert_eq!(
                    events.recv_timeout(LIMIT).unwrap(),
                    PipelineEvent::Fenced(job)
                );
                open_gate(finish);
                assert_eq!(count.recv_timeout(LIMIT).unwrap(), 0);
            });
            assert_eq!(log.query_job(job).exit.unwrap().reason, ExitReason::Exited);
        });
    });
}

#[test]
fn cancel_placement_waits_before_sending_cancel_for_an_exit_in_flight() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, finish, events) = hold_first_exit(&mut shared, true);
    with_worker(&shared, |peer, join| {
        let server = caller_server(&shared, peer);
        let job = placed_jobs(&log, join.worker_id, 1)[0];
        track_placement(&shared, &log, &join, job);
        exit_report(peer, 10, job, &join, join.worker_id);
        held.recv_timeout(LIMIT).unwrap();
        thread::scope(|scope| {
            let (done, outcome) = mpsc::channel();
            let server = &server;
            scope.spawn(move || {
                let _ = done.send(server.cancel_placement(job, LIMIT).unwrap());
            });
            let _stop = StopOnDrop(&shared);
            let finish = finish;
            assert_eq!(
                events.recv_timeout(LIMIT).unwrap(),
                PipelineEvent::Fenced(job)
            );
            open_gate(finish);
            assert_eq!(
                outcome.recv_timeout(LIMIT).unwrap(),
                CancelPlacementOutcome::NotPlaced
            );
            exit_ack(peer, 10, job);
            let marker = WorkerMessage::TerminateResponse(RESPONSE);
            shared.lock_state().workers[&join.worker_id]
                .outbound
                .enqueue(&marker, 11)
                .unwrap();
            assert_eq!(try_read(peer).unwrap(), (11, marker));
        });
    });
}

#[test]
fn zero_job_telemetry_waits_for_prior_sessions_exits_in_flight() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, finish, events) = hold_first_exit(&mut shared, true);
    with_identity(&shared, "telemetry-worker", |peer, join| {
        let job = placed_jobs(&log, join.worker_id, 1)[0];
        track_placement(&shared, &log, &join, job);
        exit_report(peer, 10, job, &join, join.worker_id);
        held.recv_timeout(LIMIT).unwrap();
        with_identity(&shared, "telemetry-worker", |next, rejoin| {
            let finish = finish;
            assert_eq!(rejoin.worker_id, join.worker_id);
            assert!(rejoin.lease_term > join.lease_term);
            write_worker_frame(next, &telemetry(&rejoin, 0), 11).unwrap();
            assert_eq!(
                events.recv_timeout(LIMIT).unwrap(),
                PipelineEvent::Fenced(job)
            );
            open_gate(finish);
            let (state, _) = shared
                .commit_cv
                .wait_timeout_while(shared.lock_state(), LIMIT, |s| s.jobs.contains_key(&job))
                .unwrap();
            assert!(!state.jobs.contains_key(&job));
            drop(state);
            let status = log.query_job(job);
            assert_eq!(status.exit.unwrap().reason, ExitReason::Exited);
            assert!(status.failed_message.is_empty());
        });
    });
}

#[test]
fn spawn_admit_reply_waits_for_an_exit_in_flight() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, finish, events) = hold_first_exit(&mut shared, true);
    with_worker(&shared, |peer, join| {
        let job = placed_jobs(&log, join.worker_id, 1)[0];
        track_placement(&shared, &log, &join, job);
        let request_id = log.query_job(job).create_request.unwrap().request_id;
        exit_report(peer, 10, job, &join, join.worker_id);
        held.recv_timeout(LIMIT).unwrap();
        thread::scope(|scope| {
            let shared_ref = &shared;
            let admit = scope.spawn(move || {
                handle_spawn_admit_reply(
                    shared_ref,
                    join.worker_id,
                    join.lease_term,
                    SpawnAdmitReply {
                        request_id,
                        job_id: job,
                        attempt: Attempt(1),
                        decision: AdmitDecision::Refused(RefusalReason::Tombstoned),
                    },
                );
            });
            let _stop = StopOnDrop(&shared);
            let finish = finish;
            assert_eq!(
                events.recv_timeout(LIMIT).unwrap(),
                PipelineEvent::Fenced(job)
            );
            open_gate(finish);
            admit.join().unwrap();
            exit_ack(peer, 10, job);
            assert_eq!(log.query_job(job).exit.unwrap().reason, ExitReason::Exited);
            assert!(shared.lock_state().pending_exits.is_empty());
        });
    });
}

#[test]
fn finish_departed_placements_waits_for_worker_exits_in_flight() {
    let dir = TempDir::new();
    let (log, mut shared) = durable(&dir);
    let (held, finish, events) = hold_first_exit(&mut shared, true);
    with_worker(&shared, |peer, join| {
        let job = placed_jobs(&log, join.worker_id, 1)[0];
        track_placement(&shared, &log, &join, job);
        exit_report(peer, 10, job, &join, join.worker_id);
        held.recv_timeout(LIMIT).unwrap();
        thread::scope(|scope| {
            let shared_ref = &shared;
            let depart = scope.spawn(move || {
                finish_departed_placements(shared_ref, join.worker_id, join.lease_term);
            });
            let _stop = StopOnDrop(&shared);
            let finish = finish;
            assert_eq!(
                events.recv_timeout(LIMIT).unwrap(),
                PipelineEvent::Fenced(job)
            );
            open_gate(finish);
            depart.join().unwrap();
            exit_ack(peer, 10, job);
            let status = log.query_job(job);
            assert_eq!(status.exit.unwrap().reason, ExitReason::Exited);
            assert!(status.failed_message.is_empty());
        });
    });
}
