use super::*;

#[test]
fn the_frame_types_read_past_are_the_protocols() {
    let report = WorkerMessage::ExitReport(exited(JobId::new(0, 1), LeaseTerm(1), 1));
    let reply = WorkerMessage::TerminateResponse(RESPONSE);
    for (msg, msg_type) in [(report, EXIT_REPORT), (reply, TERMINATE_RESPONSE)] {
        let frame = msg.encode_frame_with_version(PROTOCOL_VERSION, 0).unwrap();
        assert_eq!(FrameHeader::decode(&frame).unwrap().msg_type, msg_type);
    }
}

#[test]
fn contended_renewal_replies_before_reporting_its_wait() {
    let (resume, paused) = mpsc::channel::<()>();
    let paused = Mutex::new(paused);
    let (shared, lines, starts) = fixture(move |shared| {
        assert_unlocked(shared);
        paused
            .lock()
            .unwrap()
            .recv_timeout(3 * LIMIT)
            .expect("reply read before diagnostic");
    });
    with_worker(&shared, |peer, join| {
        starts.recv_timeout(LIMIT).unwrap(); // Initial renewal.
        let holder_line = line!() + 1;
        let state = shared.lock_state();
        renew(peer, &join);
        hold_through_threshold(&starts);
        drop(state);
        accepted(peer);
        resume.send(()).unwrap();
        let line = lines.recv_timeout(LIMIT).unwrap().unwrap();
        let fields = line
            .strip_prefix(&format!(
                "rvisor-infra-scheduler: worker {}: a lease renewal waited ",
                join.worker_id
            ))
            .unwrap();
        let (wait, rest) = fields
            .split_once(" for the scheduler's state; its last recorded acquisition was ")
            .unwrap();
        let (age, location) = rest.split_once(" earlier at ").unwrap();
        duration_field(wait);
        duration_field(age);
        let (site, column) = location.rsplit_once(':').unwrap();
        assert_eq!(site, format!("{}:{holder_line}", file!()));
        assert!(column.parse::<u32>().unwrap() > 0);
    });
}

#[test]
fn blocked_sink() {
    let (shared, lines, starts) = fixture(assert_unlocked);
    let (writing, entered) = mpsc::channel();
    let (resume, paused) = mpsc::channel::<()>();
    let drops = shared.diagnostics.dropped.clone();
    let writer = thread::spawn(move || {
        let mut first = Some(writing);
        write_lines(lines, &drops, |_| {
            if let Some(first) = first.take() {
                first.send(()).unwrap();
                let _ = paused.recv_timeout(3 * LIMIT);
            }
            Ok(())
        });
    });
    shared.diagnostics.send("first".into());
    entered.recv_timeout(LIMIT).expect("writer reached sink");
    let scheduler = shared.clone();
    with_worker(&shared, move |peer, join| {
        let _resume_on_return = resume;
        starts.recv_timeout(LIMIT).unwrap();
        for _ in 0..CAPACITY {
            scheduler.diagnostics.send("queued".into());
        }
        let state = scheduler.lock_state();
        let lease_deadline = state.workers[&join.worker_id].lease_expires_at;
        renew(peer, &join);
        hold_through_threshold(&starts);
        drop(state);
        accepted(peer);
        assert!(Instant::now() < lease_deadline);
        let deadline = Instant::now() + LIMIT;
        while scheduler.diagnostics.dropped.load(Ordering::Relaxed) == 0 {
            assert!(
                Instant::now() < deadline,
                "renewal diagnostic did not overflow"
            );
            thread::yield_now();
        }
        assert_eq!(scheduler.diagnostics.dropped.load(Ordering::Relaxed), 1);
        assert!(scheduler.state.try_lock().is_ok());
    });
    shared.diagnostics.stop();
    writer.join().unwrap();
}

#[test]
fn poller_refusal_allows_renewal_while_stderr_is_blocked() {
    let (shared, lines, _) = fixture(|_| {});
    let poller = thread::spawn({
        let shared = shared.clone();
        move || run_log_poller(shared)
    });

    let ((reply, within_lease), output) = with_worker(&shared, |peer, join| {
        let lease_deadline = shared.lock_state().workers[&join.worker_id].lease_expires_at;
        with_blocked_stderr(&shared.diagnostics, lines, || {
            shared
                .log
                .embedded()
                .unwrap()
                .append_create(
                    Some(LeaderTerm(1)),
                    sample_create_request(JobKind::Workflow),
                    100,
                )
                .unwrap();
            let deadline = Instant::now() + LIMIT;
            while shared.unsupported_kind_refusals.load(Ordering::Relaxed) == 0 {
                assert!(
                    Instant::now() < deadline,
                    "poller did not reach its refusal"
                );
                thread::yield_now();
            }
            renew(peer, &join);
            let reply = try_read(peer);
            let within_lease = Instant::now() < lease_deadline;
            (reply, within_lease)
        })
    });
    stop_shared(&shared);
    poller.join().unwrap();
    let (corr, msg) = reply.expect("worker reply while the sink held stderr");
    assert_eq!(corr, 9);
    assert!(matches!(msg, WorkerMessage::LeaseRenewResponse(r) if r.accepted));
    assert!(within_lease);
    assert!(
        output.contains("unsupported job kind JobKind::Workflow"),
        "{output}"
    );
}

#[test]
fn slow_log_write_allows_the_next_renewal_while_stderr_is_blocked() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (drain_replied, drain_reply) = mpsc::channel();
    let log_peer = thread::spawn(move || {
        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(LIMIT)).unwrap();
        stream.set_write_timeout(Some(LIMIT)).unwrap();
        loop {
            let (header, msg) = read_control_frame(&mut stream).unwrap();
            let draining =
                matches!(&msg, ControlMessage::RegisterWorker { worker } if worker.draining);
            if draining {
                // The RPC is already inside the timer. Keep it there through the bound.
                drain_reply
                    .recv_timeout(LIMIT)
                    .expect("draining renewal answered");
                thread::sleep(Duration::from_millis(251));
            }
            let reply = log.handle_control_message(msg).unwrap();
            write_control_frame(&mut stream, header.correlation_id, &reply).unwrap();
            if draining {
                break;
            }
        }
    });
    let (remote, _) = RemoteLogHandle::connect(&addr.to_string()).unwrap();
    let (diagnostics, lines) = Diagnostics::channel();
    let log = LogHandle::remote(remote).with_diagnostics(diagnostics.clone());
    let shared = Arc::new(test_shared(
        SchedulerState::new(0, LeaderTerm(1), diagnostics),
        log,
    ));
    let ((reply, within_lease), output) = with_worker(&shared, |peer, join| {
        with_blocked_stderr(&shared.diagnostics, lines, || {
            write_worker_frame(
                peer,
                &WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
                    worker_id: join.worker_id,
                    current_lease_term: join.lease_term,
                    draining: true,
                    drain_until_ms: 0,
                }),
                10,
            )
            .unwrap();
            let (corr, msg) = try_read(peer).expect("draining renewal reply");
            assert_eq!(corr, 10);
            assert!(matches!(msg, WorkerMessage::LeaseRenewResponse(r) if r.accepted));
            let deadline = shared.lock_state().workers[&join.worker_id].lease_expires_at;
            drain_replied.send(()).unwrap();
            renew(peer, &join);
            let reply = try_read(peer);
            (reply, Instant::now() < deadline)
        })
    });
    log_peer.join().unwrap();
    let (corr, msg) = reply.expect("following renewal reply while the sink held stderr");
    assert_eq!(corr, 9);
    assert!(matches!(msg, WorkerMessage::LeaseRenewResponse(r) if r.accepted));
    assert!(within_lease);
    assert!(
        output.split_once("first\n").unwrap().1.lines().any(
            |line| line.starts_with("rvisor-infra-scheduler: slow log write register_worker: ")
        ),
        "{output}"
    );
}

#[test]
fn session_backlog() {
    let (shared, lines, starts) = fixture(|_| {});
    with_worker(&shared, |peer, join| {
        starts.recv_timeout(LIMIT).unwrap();
        let mut state = shared.lock_state();
        let first = ReplySlot::new();
        state
            .pending_terminates
            .insert((join.worker_id, join.lease_term, 1), first.clone());
        let overflow = full_backlog(&shared) + 2;
        let slot = ReplySlot::new();
        state
            .pending_terminates
            .insert((join.worker_id, join.lease_term, overflow), slot.clone());
        drop(state);
        // The session clones the first waiter, then blocks delivering its reply.
        let pin = first.state.lock().unwrap();
        report(peer, 1);
        let deadline = Instant::now() + LIMIT;
        while Arc::strong_count(&first) != 3 {
            assert!(
                Instant::now() < deadline,
                "session did not reach first waiter"
            );
            thread::yield_now();
        }
        for corr in 2..=overflow {
            report(peer, corr);
        }
        renew(peer, &join);
        hold_through_threshold(&starts);
        drop(pin);
        assert_eq!(
            slot.wait_until(Instant::now() + LIMIT, &shared.stop),
            Some(RESPONSE),
            "overflow frame missing"
        );
        accepted(peer);
        let line = lines.recv_timeout(LIMIT).unwrap().unwrap();
        let prefix = format!(
            "rvisor-infra-scheduler: worker {}: handing a frame to its full session backlog of 16777216 bytes took ",
            join.worker_id
        );
        let wait = line
            .strip_prefix(&prefix)
            .unwrap()
            .strip_suffix("; no lease renewal was read meanwhile")
            .unwrap();
        duration_field(wait);
    });
}

#[test]
fn a_renewal_behind_a_burst_of_reports_is_answered_while_the_session_thread_is_held() {
    let (shared, _lines, _starts) = fixture(|_| {});
    with_worker(&shared, |peer, join| {
        let first = ReplySlot::new();
        shared
            .lock_state()
            .pending_terminates
            .insert((join.worker_id, join.lease_term, 1), first.clone());
        // The session clones the first waiter, then blocks delivering its reply.
        let pin = first.state.lock().unwrap();
        report(peer, 1);
        let deadline = Instant::now() + LIMIT;
        while Arc::strong_count(&first) != 3 {
            assert!(
                Instant::now() < deadline,
                "session did not reach first waiter"
            );
            thread::yield_now();
        }
        // More reports than a worker of 12,500 jobs sends when they all exit and are terminated.
        for corr in 2..=32_768 {
            report(peer, corr);
        }
        renew(peer, &join);
        accepted(peer);
        drop(pin);
    });
}

#[test]
fn stopping_a_scheduler_ends_a_reader_that_waits_for_room_without_queueing_its_frame() {
    let (shared, _lines, starts) = fixture(|_| {});
    with_worker(&shared, |peer, join| {
        starts.recv_timeout(LIMIT).unwrap();
        let first = ReplySlot::new();
        shared
            .lock_state()
            .pending_terminates
            .insert((join.worker_id, join.lease_term, 1), first.clone());
        // The session clones the first waiter, then blocks delivering its reply.
        let pin = first.state.lock().unwrap();
        report(peer, 1);
        let deadline = Instant::now() + LIMIT;
        while Arc::strong_count(&first) != 3 {
            assert!(
                Instant::now() < deadline,
                "session did not reach first waiter"
            );
            thread::yield_now();
        }
        for corr in 2..=full_backlog(&shared) + 2 {
            report(peer, corr);
        }
        starts.recv_timeout(LIMIT).expect("reader blocked");
        shared.stop.store(true, Ordering::Release);
        let deadline = Instant::now() + LIMIT;
        while shared.lock_state().workers.contains_key(&join.worker_id) {
            assert!(Instant::now() < deadline, "reader did not leave its wait");
            thread::yield_now();
        }
        // The session now handles what was queued; a frame it never counted would panic it,
        // and the connection's thread passes that panic on to this test.
        drop(pin);
    });
}

#[test]
fn a_frame_larger_than_the_backlog_is_queued_alone_and_nothing_is_counted_twice() {
    let backlog = SessionBacklog::new(100);
    assert!(backlog.try_add(60));
    assert!(!backlog.try_add(41));
    assert!(backlog.try_add(40));
    assert!(!backlog.try_add(1));
    assert!(!backlog.add(1, || false), "counted without room");
    backlog.remove(60);
    backlog.remove(40);
    assert!(backlog.try_add(usize::MAX), "a frame alone is refused");
    assert!(!backlog.try_add(1));
    backlog.remove(usize::MAX);
    assert_eq!(*backlog.bytes.lock().unwrap(), 0);
}

#[test]
fn a_backlog_is_full_by_its_bytes_however_few_frames_hold_them() {
    let (shared, _lines, starts) = fixture(|_| {});
    with_worker(&shared, |peer, join| {
        starts.recv_timeout(LIMIT).unwrap();
        let first = ReplySlot::new();
        shared
            .lock_state()
            .pending_terminates
            .insert((join.worker_id, join.lease_term, 1), first.clone());
        // The session clones the first waiter, then blocks delivering its reply.
        let pin = first.state.lock().unwrap();
        report(peer, 1);
        let deadline = Instant::now() + LIMIT;
        while Arc::strong_count(&first) != 3 {
            assert!(
                Instant::now() < deadline,
                "session did not reach first waiter"
            );
            thread::yield_now();
        }
        let telemetry = telemetry(&join, 6_000)
            .encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, 2)
            .unwrap();
        // Each is read into 64 KiB or 96 KiB; the 16 MiB of a backlog hold 255 at most. The
        // writer may block on a full socket once the reader has stopped, so it is not this thread.
        assert!((60_000..65_536).contains(&telemetry.len()));
        let mut writer = peer.try_clone().unwrap();
        let written = thread::spawn(move || {
            (0..264)
                .take_while(|_| writer.write_all(&telemetry).is_ok())
                .count()
        });
        starts.recv_timeout(LIMIT).expect("reader blocked");
        drop(pin);
        assert_eq!(written.join().unwrap(), 264);
    });
}

#[test]
fn the_frame_a_session_thread_is_handling_is_off_the_backlog() {
    let (shared, _lines, _starts) = fixture(|_| {});
    with_worker(&shared, |peer, join| {
        let first = ReplySlot::new();
        shared
            .lock_state()
            .pending_terminates
            .insert((join.worker_id, join.lease_term, 1), first.clone());
        // The session clones the first waiter, then blocks delivering its reply.
        let pin = first.state.lock().unwrap();
        report(peer, 1);
        let deadline = Instant::now() + LIMIT;
        while Arc::strong_count(&first) != 3 {
            assert!(
                Instant::now() < deadline,
                "session did not reach first waiter"
            );
            thread::yield_now();
        }
        // Exactly a backlog's worth behind the frame in hand: the reader gets through them all.
        for corr in 2..=full_backlog(&shared) + 1 {
            report(peer, corr);
        }
        renew(peer, &join);
        accepted(peer);
        drop(pin);
    });
}

#[test]
fn a_queued_frame_is_counted_by_the_capacity_of_its_buffer() {
    let mut payload = Vec::with_capacity(4096);
    payload.extend_from_slice(&[0; 11]);
    assert_eq!(queued_bytes(&payload), size_of::<QueuedFrame>() + 4096);
}
