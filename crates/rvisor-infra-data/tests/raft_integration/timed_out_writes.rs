use super::*;

/// #1991. A write answered `Timeout` that commits afterwards, on a leader that goes on leading
/// in the same term, has to reach the leader's own object: the next answer computed from the
/// object, and the next read, must agree with the log.
#[test]
fn raft_3node_a_write_answered_timeout_that_commits_later_reaches_the_leaders_object() {
    let (cluster, leader, followers) = cluster_with_short_write_wait("timeout-then-commit");
    let mut cli = cluster.replicas[&leader].client();
    let counter = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "late", "adds"))
        .expect("create counter")
        .object_id;
    let read_only = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "late", "read"))
        .expect("create counter")
        .object_id;
    let serial = cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "late",
            "serial",
        ))
        .unwrap()
        .object_id;
    for c in [counter, read_only, serial] {
        assert_eq!(cli.counter_add(c, 1, true).expect("first add"), 1);
    }
    let term = cluster.replicas[&leader].raft.leader_term();
    let applied = cluster.replicas[&leader].raft.applied_index();

    set_partitioned(&cluster, &followers, true);
    for c in [counter, read_only] {
        let res = cli.counter_add(c, 1, true);
        assert!(
            matches!(res, Err(DataError::Timeout(_))),
            "an add with no quorum: {res:?}"
        );
    }
    assert!(matches!(
        cli.counter_set(serial, 20, true),
        Err(DataError::Timeout(_))
    ));
    reconnect_and_wait(&cluster, &followers, applied, 3);
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(cluster.replicas[&leader].raft.leader_term(), term);

    // Reached by a later write: its answer counts the add that timed out.
    let mut cli = cluster.replicas[&leader].client();
    assert_eq!(cli.counter_add(counter, 1, true).expect("third add"), 3);
    // Reached by a read alone.
    assert_eq!(cli.counter_get(read_only, false).expect("counter_get"), 2);

    cluster.wait_all_applied(
        cluster.replicas[&leader].raft.last_index(),
        Duration::from_secs(10),
    );
    let mut on_follower = cluster.replicas[&followers[0]].client();
    for (c, want) in [(counter, 3), (read_only, 2), (serial, 20)] {
        assert_eq!(on_follower.counter_get(c, true).expect("stale read"), want);
        assert_eq!(cli.counter_get(c, false).expect("counter_get"), want);
    }
}

/// #1991 for a queue: a put and a one-call removal answered `Timeout` both commit later. The
/// leader must then hold what the log holds: the put's message is there to deliver, and the
/// removed message is gone, not delivered a second time.
#[test]
fn raft_3node_queue_writes_answered_timeout_that_commit_later_are_in_the_leaders_queue() {
    let (cluster, leader, followers) = cluster_with_short_write_wait("timeout-then-commit-q");
    let mut cli = cluster.replicas[&leader].client();
    let queue = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "late", "q"))
        .expect("create queue")
        .object_id;
    cli.queue_put_batch(queue, &["m0", "m1"], true)
        .expect("puts with a quorum");
    let term = cluster.replicas[&leader].raft.leader_term();
    let applied = cluster.replicas[&leader].raft.applied_index();

    set_partitioned(&cluster, &followers, true);
    let removal = cli.queue_get(queue, "reader", 1, 0, 60_000, true);
    assert!(
        matches!(removal, Err(DataError::Timeout(_))),
        "a removal with no quorum: {removal:?}"
    );
    let put = cli.queue_put_batch(queue, &["m2"], true);
    assert!(
        matches!(put, Err(DataError::Timeout(_))),
        "a put with no quorum: {put:?}"
    );
    reconnect_and_wait(&cluster, &followers, applied, 2);
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(cluster.replicas[&leader].raft.leader_term(), term);

    let shape = |r: &rvisor_infra_data::QueuePeekResp| -> Vec<(u64, String)> {
        r.entries
            .iter()
            .map(|e| (e.seq, String::from_utf8_lossy(&e.preview).into_owned()))
            .collect()
    };
    let mut cli = cluster.replicas[&leader].client();
    let on_leader = shape(
        &cli.queue_peek(queue, None, 100, 64, false)
            .expect("peek on the leader"),
    );
    let on_follower = shape(
        &cluster.replicas[&followers[0]]
            .client()
            .queue_peek(queue, None, 100, 64, true)
            .expect("stale peek on a follower"),
    );
    assert_eq!(on_leader, on_follower, "leader's memory, follower's log");
    let bodies: Vec<&str> = on_leader.iter().map(|(_, b)| b.as_str()).collect();
    assert_eq!(bodies, ["m1", "m2"]);

    let drained = cli
        .queue_get(queue, "reader", 100, 0, 60_000, true)
        .expect("drain");
    let drained: Vec<&[u8]> = drained.iter().map(|d| d.payload.as_slice()).collect();
    assert_eq!(drained, [b"m1".as_slice(), b"m2".as_slice()]);
    // Each was delivered once: nothing is left on the leader or in the log.
    let again = cli
        .queue_get(queue, "reader", 100, 0, 60_000, true)
        .expect("second drain");
    assert!(again.is_empty(), "delivered twice: {again:?}");
    cluster.wait_all_applied(
        cluster.replicas[&leader].raft.last_index(),
        Duration::from_secs(10),
    );
    let left = cluster.replicas[&followers[0]]
        .client()
        .queue_peek(queue, None, 100, 64, true)
        .expect("stale peek on a follower");
    assert!(left.entries.is_empty(), "{:?}", shape(&left));
}

/// A write answered `Timeout` whose entry is lost with the leadership leaves nothing on the node
/// that proposed it, and the object goes on serving when that node leads again.
#[test]
fn raft_3node_a_write_answered_timeout_and_then_lost_is_not_applied() {
    let (mut cluster, leader, followers) = cluster_with_short_write_wait("timeout-then-lost");
    let client = |replica: &RaftDataReplica| {
        let client = replica.client();
        bound_client_waits(&client);
        client
    };
    let mut cli = client(&cluster.replicas[&leader]);
    let counter = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "late", "lost"))
        .expect("create counter")
        .object_id;
    assert_eq!(cli.counter_add(counter, 1, true).expect("first add"), 1);
    cluster.wait_all_applied(
        cluster.replicas[&leader].raft.applied_index(),
        Duration::from_secs(10),
    );

    // The leader alone proposes an add that nobody else ever sees, then is replaced.
    cluster.replicas[&leader].raft.set_partitioned(true);
    let res = cli.counter_add(counter, 1, true);
    assert!(
        matches!(res, Err(DataError::Timeout(_))),
        "an add with no quorum: {res:?}"
    );
    let next = cluster
        .wait_for_leader(Duration::from_secs(20), Some(leader))
        .expect("a follower takes over");
    assert!(followers.contains(&next));
    assert_eq!(
        client(&cluster.replicas[&next])
            .counter_add(counter, 10, true)
            .expect("add on the new leader"),
        11
    );
    cluster.replicas[&leader].raft.set_partitioned(false);
    cluster.wait_all_applied(
        cluster.replicas[&next].raft.last_index(),
        Duration::from_secs(20),
    );

    // A stale wire read refreshes the follower. Sample its serving catalog first,
    // after polling the lost receipt, to check the old incarnation itself.
    let old = cluster.replicas[&leader].server.as_ref().unwrap().service();
    old.tick_reaper();
    let image = old.encode_snapshot(0, LeaderTerm(0)).unwrap();
    let observed = DataService::in_memory();
    observed.restore_snapshot(&image).unwrap();
    let mut out = BinWriter::new();
    observed
        .dispatch_frame(
            Opcode::CounterGet,
            0,
            1,
            counter.to_le_bytes().to_vec(),
            &mut out,
        )
        .0
        .unwrap();
    assert_eq!(BinReader::new(out.as_slice()).read_i64().unwrap(), 1);

    // Refresh from the committed log, then continue writing after another election.
    assert_eq!(
        client(&cluster.replicas[&leader])
            .counter_get(counter, true)
            .expect("stale read on the old leader"),
        11
    );
    cluster.kill_node(next);
    let last = cluster
        .wait_for_leader(Duration::from_secs(20), Some(next))
        .expect("a leader after the kill");
    let mut cli = client(&cluster.replicas[&last]);
    assert_eq!(cli.counter_add(counter, 100, true).expect("add"), 111);
}

/// An operation that decides on the applied state waits for a write ahead of it whose outcome is
/// not known yet. A `CounterCas` issued while an add answered `Timeout` is still in the log must
/// compare against the value with that add once it has committed.
#[test]
fn raft_3node_a_compare_and_set_waits_for_a_write_whose_outcome_is_unknown() {
    let (cluster, leader, followers) = cluster_with_short_write_wait("cas-behind-unknown");
    let mut cli = cluster.replicas[&leader].client();
    let counter = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "late", "cas"))
        .expect("create counter")
        .object_id;
    assert_eq!(cli.counter_add(counter, 1, true).expect("first add"), 1);
    let applied = cluster.replicas[&leader].raft.applied_index();

    set_partitioned(&cluster, &followers, true);
    let res = cli.counter_add(counter, 1, true);
    assert!(
        matches!(res, Err(DataError::Timeout(_))),
        "an add with no quorum: {res:?}"
    );
    let swap = {
        let mut cli = cluster.replicas[&leader].client();
        thread::spawn(move || cli.counter_cas(counter, 2, 50, true))
    };
    thread::sleep(Duration::from_millis(100));
    assert!(
        !swap.is_finished(),
        "the compare-and-set answered while the add ahead of it was undecided"
    );
    reconnect_and_wait(&cluster, &followers, applied, 2);

    let resp = swap
        .join()
        .expect("swap thread")
        .expect("compare-and-set after the followers are back");
    assert!(
        resp.swapped,
        "compared against a value without the add: {resp:?}"
    );
    let mut cli = cluster.replicas[&leader].client();
    assert_eq!(cli.counter_get(counter, false).expect("counter_get"), 50);
    assert_eq!(
        cluster.replicas[&followers[0]]
            .client()
            .counter_get(counter, true)
            .expect("stale read on a follower"),
        50
    );
}

/// From the orchestrator's fleet run on #1991. The only put to a queue is answered `Timeout` and
/// commits later; nothing touches the queue on the leader in between. A long poll must find the
/// message, not come back empty and leave it for the next call.
#[test]
fn long_poll_consumes_a_late_put_already_applied_on_a_follower() {
    let (cluster, leader, followers) = cluster_with_short_write_wait("late-put-long-poll");
    let mut cli = cluster.replicas[&leader].client();
    let q = cli
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "late", "lonely"))
        .expect("create queue")
        .object_id;
    let term = cluster.replicas[&leader].raft.leader_term();
    let applied = cluster.replicas[&leader].raft.applied_index();
    set_partitioned(&cluster, &followers, true);
    assert!(matches!(
        cli.queue_put_batch(q, &["only"], true),
        Err(DataError::Timeout(_))
    ));
    reconnect_and_wait(&cluster, &followers, applied, 1);
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(cluster.replicas[&leader].raft.leader_term(), term);
    let held = cluster.replicas[&followers[0]]
        .client()
        .queue_peek(q, None, 10, 64, true)
        .expect("stale peek on a follower");
    assert_eq!(held.entries[0].preview.as_slice(), b"only");

    let first = cli
        .queue_get(q, "single-reader", 1, 300, 60_000, true)
        .expect("long poll");
    let second = cli
        .queue_get(q, "single-reader", 1, 0, 60_000, true)
        .expect("immediate get");
    let bodies = |items: Vec<rvisor_infra_data::QueueDelivery>| {
        items.into_iter().map(|i| i.payload).collect::<Vec<_>>()
    };
    assert_eq!(
        (bodies(first), bodies(second)),
        (vec![b"only".to_vec()], vec![])
    );
}

/// A consumer already asleep in a long poll when a put answered `Timeout` commits is woken with
/// the message, by one-call removal (`auto_ack`) and by claim.
fn waiting_consumer_wakes_when_a_timed_out_put_commits(label: &str, auto_ack: bool) {
    let (cluster, leader, followers) = cluster_with_short_write_wait(label);
    let mut cli = cluster.replicas[&leader].client();
    let q = cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "late",
            "future-message",
        ))
        .expect("create queue")
        .object_id;
    let term = cluster.replicas[&leader].raft.leader_term();
    let applied = cluster.replicas[&leader].raft.applied_index();
    set_partitioned(&cluster, &followers, true);
    assert!(matches!(
        cli.queue_put_batch(q, &["only"], true),
        Err(DataError::Timeout(_))
    ));

    let mut consumer = cluster.replicas[&leader].client();
    let (started, running) = std::sync::mpsc::channel();
    let waiter = thread::spawn(move || {
        started.send(()).unwrap();
        consumer.queue_get(q, "only-reader", 1, 1500, 60_000, auto_ack)
    });
    running.recv().unwrap();
    thread::sleep(Duration::from_millis(250));
    assert!(!waiter.is_finished());

    reconnect_and_wait(&cluster, &followers, applied, 1);
    let got = waiter
        .join()
        .expect("consumer thread")
        .expect("long poll across the reconnection");
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(cluster.replicas[&leader].raft.leader_term(), term);
    assert_eq!(
        got.into_iter().map(|i| i.payload).collect::<Vec<_>>(),
        vec![b"only".to_vec()]
    );
}

#[test]
fn a_waiting_consumer_wakes_when_a_timed_out_put_commits() {
    waiting_consumer_wakes_when_a_timed_out_put_commits("late-put-wake-sleeper", true);
}

#[test]
fn a_waiting_claim_wakes_when_a_timed_out_put_commits() {
    waiting_consumer_wakes_when_a_timed_out_put_commits("late-put-wake-claim", false);
}

/// A put with a maximum wait is answered `Timeout`, commits later, and is applied on the leader
/// with nobody touching the queue. The leader's reaper still expires the message: the expiry
/// reaches the replicated state.
#[test]
fn a_timed_out_put_with_a_maximum_wait_expires_after_it_commits() {
    let (cluster, leader, followers) = cluster_with_short_write_wait("late-put-expires");
    let mut cli = cluster.replicas[&leader].client();
    let q = cli
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "late",
            "expiring",
        ))
        .expect("create queue")
        .object_id;
    let term = cluster.replicas[&leader].raft.leader_term();
    let applied = cluster.replicas[&leader].raft.applied_index();

    set_partitioned(&cluster, &followers, true);
    assert!(matches!(
        cli.queue_put_batch_with_max_wait(q, &[b"m".as_slice()], 500, true),
        Err(DataError::Timeout(_))
    ));
    reconnect_and_wait(&cluster, &followers, applied, 1);

    cluster.clock.advance_ms(600);
    cluster.wait_all_applied(applied + 2, Duration::from_secs(10));
    let st = cluster.replicas[&leader]
        .raft
        .query_state(move |sm| sm_queue_stats(sm, q))
        .expect("query_state");
    assert_eq!((st.queued, st.total_expired), (0, 1));
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(cluster.replicas[&leader].raft.leader_term(), term);
}

/// Several queues each have a put answered `Timeout` and a consumer asleep in a long poll when
/// the puts commit: every consumer is woken with its own message.
#[test]
fn consumers_on_several_queues_wake_when_their_timed_out_puts_commit() {
    const QUEUES: usize = 4;
    let (cluster, leader, followers) = cluster_with_short_write_wait("late-puts-many-queues");
    let mut cli = cluster.replicas[&leader].client();
    bound_client_waits(&cli);
    let queues: Vec<u64> = (0..QUEUES)
        .map(|i| {
            cli.create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Queue,
                "late",
                format!("q{i}"),
            ))
            .expect("create queue")
            .object_id
        })
        .collect();
    let term = cluster.replicas[&leader].raft.leader_term();
    let applied = cluster.replicas[&leader].raft.applied_index();
    set_partitioned(&cluster, &followers, true);
    // Together, so that the followers are cut off for one write wait and not four, which is
    // longer than the shortest election timeout.
    thread::scope(|scope| {
        let puts: Vec<_> = queues
            .iter()
            .enumerate()
            .map(|(i, &q)| {
                let mut writer = cluster.replicas[&leader].client();
                bound_client_waits(&writer);
                scope.spawn(move || writer.queue_put_batch(q, &[format!("m{i}")], true))
            })
            .collect();
        for put in puts {
            assert!(matches!(
                put.join().expect("writer thread"),
                Err(DataError::Timeout(_))
            ));
        }

        let waiters: Vec<_> = queues
            .iter()
            .map(|&q| {
                let mut consumer = cluster.replicas[&leader].client();
                bound_client_waits(&consumer);
                scope.spawn(move || {
                    let got = consumer.queue_get(q, "reader", 1, 30_000, 60_000, true);
                    (Instant::now(), got)
                })
            })
            .collect();
        let service = cluster.replicas[&leader].server.as_ref().unwrap().service();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !queues.iter().all(|&q| service.queue_has_waiters(q)) {
            assert!(
                Instant::now() < deadline,
                "consumers did not enter their long polls"
            );
            thread::sleep(Duration::from_millis(1));
        }

        let reconnected = Instant::now();
        set_partitioned(&cluster, &followers, false);
        for (i, waiter) in waiters.into_iter().enumerate() {
            let (returned, got) = waiter.join().expect("consumer thread");
            let elapsed = returned.duration_since(reconnected);
            assert!(
                elapsed < Duration::from_secs(5),
                "queue {i} took {elapsed:?} after reconnect"
            );
            let got = got.expect("long poll across the reconnection");
            assert_eq!(
                got.into_iter().map(|d| d.payload).collect::<Vec<_>>(),
                vec![format!("m{i}").into_bytes()],
                "queue {i}"
            );
        }
    });
    cluster.wait_all_applied(applied + QUEUES as u64, Duration::from_secs(10));
    assert!(cluster.replicas[&leader].raft.is_leader());
    assert_eq!(cluster.replicas[&leader].raft.leader_term(), term);
}
