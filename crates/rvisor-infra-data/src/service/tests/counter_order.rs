use super::*;

#[derive(Clone, Copy, Debug)]
enum Write {
    Set,
    Add(i64),
    Cas,
}

fn ordinary_write(write: Write, initial: i64) {
    let dir = fresh_dir("ordinary-counter-order");
    let mut node = start_timed(&dir.0);
    let id = node.counter;
    node.client.counter_set(id, initial, true).unwrap();
    let svc = node.srv.service();
    let entry = svc.lookup_object_unchecked(id).unwrap();
    let mut writer = fixture_client(&node.srv);
    let mut other = fixture_client(&node.srv);
    let (parked, waited, pending, durable, volatile) = thread::scope(|scope| {
        let pause = pause_add(svc, id);
        let add = scope.spawn(|| writer.counter_add(id, 1, true));
        let parked = pause.reached(1);
        let pending = entry.pending_applies.pending_count();
        let before = svc.durable_timing().gate_waits;
        let volatile = scope.spawn(|| match write {
            Write::Set => other.counter_set(id, i64::MAX, false).map(|(old, _)| old),
            Write::Add(delta) => other.counter_add(id, delta, false),
            Write::Cas => other
                .counter_cas(id, initial, i64::MAX, false)
                .map(|r| r.current_value),
        });
        let waited = until(
            || {
                volatile.is_finished()
                    || if pending == 0 {
                        svc.durable_timing().gate_waits > before
                    } else {
                        has_waiter(&entry)
                    }
            },
            PROGRESS,
        ) && !volatile.is_finished();
        drop(pause);
        (
            parked,
            waited,
            pending,
            add.join().unwrap(),
            volatile.join().unwrap(),
        )
    });
    let volatile = volatile.map_err(|e| e.status_code());
    let durable = durable.map_err(|e| e.status_code());
    match (write, volatile) {
        (Write::Set, Ok(old)) => {
            other.counter_set(id, old, false).unwrap();
        }
        (Write::Cas, Ok(i64::MAX)) => {
            other.counter_set(id, initial, false).unwrap();
        }
        (Write::Add(delta), Ok(_)) => {
            other.counter_add(id, -delta, false).unwrap();
        }
        _ => {}
    }
    let expected = initial + 1;
    let live = node.counter();
    let replay = node.counter_after_restart(&dir.0);
    assert_eq!(
        (durable, volatile, live, replay),
        (
            Ok(expected),
            match write {
                Write::Add(delta) => expected.checked_add(delta).ok_or(StatusCode::BoundViolated),
                _ => Ok(expected),
            },
            expected,
            expected
        )
    );
    assert_eq!(pending, usize::from(initial == H));
    assert!(parked && waited);
}

#[test]
fn serial_add_before_set() {
    ordinary_write(Write::Set, H + 1);
}

#[test]
fn serial_add_before_add() {
    ordinary_write(Write::Add(i64::MAX - (H + 1)), H + 1);
}

#[test]
fn serial_add_before_reversible_add() {
    ordinary_write(Write::Add(1), H + 1);
}

#[test]
fn serial_add_before_cas() {
    ordinary_write(Write::Cas, H + 1);
}

#[test]
fn pipelined_add_before_set() {
    ordinary_write(Write::Set, H);
}

#[test]
fn pipelined_add_before_add() {
    ordinary_write(Write::Add(i64::MAX - H), H);
}

#[test]
fn pipelined_add_before_reversible_add() {
    ordinary_write(Write::Add(1), H);
}

#[test]
fn pipelined_add_before_cas() {
    ordinary_write(Write::Cas, H);
}

// Pause inside the primitive so releasing the gate immediately before the call is observable.
fn pause_mutation(entry: &ObjectEntry) -> Pause {
    let PrimitiveBody::Counter(counter) = &entry.body else {
        unreachable!()
    };
    let (pause, park) = Pause::new();
    let first = AtomicBool::new(true);
    assert!(
        counter
            .before_mutation
            .set(Box::new(move || {
                if first.swap(false, Ordering::AcqRel) {
                    park();
                }
            }))
            .is_ok()
    );
    pause
}

fn unlogged_first(is_merge: bool) {
    let dir = fresh_dir("unlogged-first");
    let mut node = start_timed(&dir.0);
    let initial = H + 1;
    let id = node.counter;
    let tally = (i64::MAX - initial) as u64;
    node.client.counter_set(id, initial, true).unwrap();
    let svc = node.srv.service();
    let entry = svc.lookup_object_unchecked(id).unwrap();
    let pause = pause_mutation(&entry);
    let mut other = fixture_client(&node.srv);
    let mut writer = fixture_client(&node.srv);
    let validation = pause_add(svc, id);
    let (parked, entered, held, validated, first, add) = thread::scope(|scope| {
        let first = scope.spawn(|| {
            if is_merge {
                merge(&mut other, "c", 42, tally, 0)
            } else {
                other.counter_set(id, i64::MAX, false).map(|(_, v)| v)
            }
        });
        let parked = pause.reached(1);
        let held = matches!(
            entry.durable_gate.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        );
        let before = svc.durable_timing().gate_waits;
        let add = scope.spawn(|| writer.counter_add(id, 1, true));
        let entered = until(|| svc.durable_timing().gate_waits > before, PROGRESS);
        // If the guard is shortened, force validation before the unlogged mutation.
        if !held {
            validation.reached(1);
        }
        drop(pause);
        let first = first.join().unwrap();
        let validated = validation.arrivals.load(Ordering::Acquire);
        drop(validation);
        (parked, entered, held, validated, first, add.join().unwrap())
    });
    let reset = if is_merge {
        merge(&mut other, "c", 42, tally, tally).unwrap()
    } else {
        other.counter_set(id, initial, false).unwrap().1
    };
    let live = node.counter();
    let replay = node.counter_after_restart(&dir.0);
    assert_eq!(
        (
            first.unwrap(),
            add.map_err(|e| e.status_code()),
            reset,
            live,
            replay
        ),
        (
            i64::MAX,
            Err(StatusCode::BoundViolated),
            initial,
            initial,
            initial
        )
    );
    assert!(parked && entered && held && validated == 0);
}

#[test]
fn set_first_holds_gate_through_mutation() {
    unlogged_first(false);
}

#[test]
fn merge_first_holds_gate_through_mutation() {
    unlogged_first(true);
}

#[test]
fn bounded_add_reaches_max_before_volatile_add() {
    bounded_add_race(false);
}

#[test]
fn bounded_add_holds_gate_after_wal_commit() {
    bounded_add_race(true);
}

fn bounded_add_race(committed: bool) {
    let dir = fresh_dir("bounded-race");
    let mut node = start_timed(&dir.0);
    let id = bounded_counter(
        &mut node,
        CreateOrOpenReq::named(ObjectKind::Counter, "sync", "limited"),
        1,
    );
    let svc = node.srv.service();
    let mut writer = fixture_client(&node.srv);
    let mut other = fixture_client(&node.srv);
    let before_wal = node.log.last_index();
    let (parked, waited, wal, add, second) = thread::scope(|scope| {
        let pause = if committed {
            pause_mutation(&svc.lookup_object_unchecked(id).unwrap())
        } else {
            pause_add(svc, id)
        };
        let add = scope.spawn(|| writer.counter_add(id, 1, true));
        let parked = pause.reached(1);
        let wal = node.log.last_index();
        let before = svc.durable_timing().gate_waits;
        let second = scope.spawn(|| other.counter_add(id, 1, false));
        let waited = until(
            || svc.durable_timing().gate_waits > before || second.is_finished(),
            PROGRESS,
        ) && !second.is_finished();
        drop(pause);
        (
            parked,
            waited,
            wal,
            add.join().unwrap(),
            second.join().unwrap(),
        )
    });
    node.counter = id;
    let live = node.counter();
    let replay = node.counter_after_restart(&dir.0);
    assert_eq!(
        (
            add.map_err(|e| e.status_code()),
            second.map_err(|e| e.status_code()),
            live,
            replay
        ),
        (Ok(1), Err(StatusCode::BoundViolated), 1, 1)
    );
    assert_eq!(wal, before_wal + u64::from(committed));
    assert!(parked && waited);
}

fn fenced_counter(node: &mut Node) -> (JobId, u64) {
    let job = JobId::new(0, 1);
    let (sid, _) = node.client.session_open_fenced(60_000, job, 1).unwrap();
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "sync", sid);
    req.consistency = Consistency::Global;
    (job, node.client.create_or_open(&req).unwrap().object_id)
}

fn set_during_revocation(prefixed: bool) {
    let dir = fresh_dir("set-during-revocation");
    let mut node = start_timed(&dir.0);
    let x = node.counter;
    let p = if prefixed {
        named_counter(&mut node, "p")
    } else {
        x
    };
    let (job, y) = fenced_counter(&mut node);
    let mut setter = fixture_client(&node.srv);
    let mut admin = fixture_client(&node.srv);
    let svc = node.srv.service();
    let entry = svc.lookup_object_unchecked(x).unwrap();
    let (at_p, hold_p) = Pause::new();
    let (at_y, hold_y) = Pause::new();
    let first = AtomicBool::new(true);
    let (send, setup) = mpsc::channel();
    let mutator = Mutex::new(fixture_client(&node.srv));
    assert!(
        svc.before_burst_or_add_gate
            .set(Box::new(move |id, _| {
                if id == p && first.swap(false, Ordering::AcqRel) {
                    let result = mutator.lock().unwrap().counter_set(p, H + 1, true);
                    let _ = send.send(result);
                    if prefixed {
                        hold_p();
                    }
                } else if id == y {
                    hold_y();
                }
            }))
            .is_ok()
    );
    let serial = (!prefixed).then(|| pause_add(svc, p));
    let frames = if prefixed {
        vec![(x, 1), (p, 1), (y, 1), (y, 1)]
    } else {
        vec![(p, 1), (y, 1)]
    };
    let (parked, waited, revoked, absent, second_gate, set, reset, replies) =
        thread::scope(|scope| {
            let burst = scope.spawn(|| node.pipelined_counter_adds(frames.into_iter()));
            let parked = serial.as_ref().unwrap_or(&at_p).reached(1);
            let revoked = admin.session_open_fenced(60_000, job, 2);
            let absent = admin.counter_get(y, false).map_err(|e| e.status_code());
            let before = svc.durable_timing().gate_waits;
            let write = scope.spawn(|| setter.counter_set(x, i64::MAX, false));
            let waited = until(
                || {
                    write.is_finished()
                        || if prefixed {
                            has_waiter(&entry)
                        } else {
                            svc.durable_timing().gate_waits > before
                        }
                },
                PROGRESS,
            ) && !write.is_finished();
            drop(serial);
            drop(at_p);
            let second_gate = at_y.reached(1);
            let set = write.join().unwrap();
            let reset = set
                .as_ref()
                .ok()
                .map(|(prev, _)| admin.counter_set(x, *prev, false));
            drop(at_y);
            (
                parked,
                waited,
                revoked,
                absent,
                second_gate,
                set,
                reset,
                burst.join().unwrap(),
            )
        });
    let read =
        |client: &mut DataClient, id| client.counter_get(id, false).map_err(|e| e.status_code());
    let live = [
        read(&mut node.client, x),
        read(&mut node.client, p),
        read(&mut node.client, y),
    ];
    drop(node);
    let mut node = start(&dir.0);
    let replay = [
        read(&mut node.client, x),
        read(&mut node.client, p),
        read(&mut node.client, y),
    ];
    let expected = if prefixed { 1 } else { H + 2 };
    let gone = Err(StatusCode::NotFound);
    let expected_replies = if prefixed {
        vec![Ok(1), Ok(H + 2), Ok(1), gone]
    } else {
        vec![Ok(H + 2), Ok(1)]
    };
    assert_eq!(
        (&replies, live, replay),
        (
            &expected_replies,
            [Ok(expected), Ok(H + 2), gone],
            [Ok(expected), Ok(H + 2), gone]
        )
    );
    assert_eq!(setup.try_recv().unwrap().unwrap(), (0, H + 1));
    assert_eq!(absent, gone);
    assert!(revoked.is_ok());
    assert_eq!(set.unwrap(), (expected, i64::MAX));
    assert_eq!(reset.unwrap().unwrap(), (i64::MAX, expected));
    assert!(parked && waited && second_gate);
}

#[test]
fn set_during_lost_headroom_redispatch() {
    set_during_revocation(false);
}

#[test]
fn set_during_prefix_drain() {
    set_during_revocation(true);
}

fn read_before_and_after_restart<const N: usize>(
    mut node: Node,
    dir: &Path,
    ids: [u64; N],
) -> ([i64; N], [i64; N]) {
    let live = ids.map(|id| node.client.counter_get(id, false).unwrap());
    drop(node);
    let mut reopened = start(dir);
    let replay = ids.map(|id| reopened.client.counter_get(id, false).unwrap());
    (live, replay)
}

#[test]
fn set_during_busy_gate_drain() {
    let dir = fresh_dir("set-at-busy-gate");
    let mut node = start_timed(&dir.0);
    let x = node.counter;
    let y = named_counter(&mut node, "y");
    let z = named_counter(&mut node, "z");
    node.client.counter_set(x, H, true).unwrap();
    let svc = node.srv.service();
    let entry = svc.lookup_object_unchecked(x).unwrap();
    let blocking = pending_at_blocking_gate(svc, y, &entry);
    let mut setter = fixture_client(&node.srv);
    let mut other = fixture_client(&node.srv);
    let pause = Pause::install(svc, move |id, pending| id == y && pending);
    let (replies, (parked, waited, drained, set, visible, reset)) = while_gate_is_held(
        &node,
        y,
        || node.pipelined_counter_adds([(x, 1), (y, 1), (z, 1), (x, 1)].into_iter()),
        |_gate| {
            thread::scope(|scope| {
                let parked = pause.reached(1);
                let write = scope.spawn(|| setter.counter_set(x, i64::MAX, false));
                let waited = until(|| write.is_finished() || has_waiter(&entry), PROGRESS)
                    && !write.is_finished();
                drop(pause);
                let drained = blocking.recv_timeout(PROGRESS);
                let set = write.join().unwrap();
                let visible = other.counter_get(x, false);
                let reset = set
                    .as_ref()
                    .ok()
                    .map(|(prev, _)| other.counter_set(x, *prev, false));
                (parked, waited, drained, set, visible, reset)
            })
        },
    );
    let (live, replay) = read_before_and_after_restart(node, &dir.0, [x, y, z]);
    assert_eq!(
        (replies, live, replay),
        (
            vec![Ok(H + 1), Ok(1), Ok(1), Ok(H + 2)],
            [H + 2, 1, 1],
            [H + 2, 1, 1]
        )
    );
    assert_eq!(set.unwrap(), (H + 1, i64::MAX));
    assert_eq!(visible.unwrap(), i64::MAX);
    assert_eq!(reset.unwrap().unwrap(), (i64::MAX, H + 1));
    assert_eq!(drained.unwrap(), 0);
    assert!(parked && waited);
}

#[test]
fn set_releases_burst_returning_to_its_gate() {
    let dir = fresh_dir("set-return-to-gate");
    let mut node = start_timed(&dir.0);
    let x = node.counter;
    let y = named_counter(&mut node, "y");
    let svc = node.srv.service();
    let entry = svc.lookup_object_unchecked(x).unwrap();
    let blocking = pending_at_blocking_gate(svc, x, &entry);
    let mut setter = fixture_client(&node.srv);
    let (parked, waited, done, set, replies) = thread::scope(|scope| {
        let pause = Pause::install(svc, move |id, pending| id == x && pending);
        let writer =
            scope.spawn(|| node.pipelined_counter_adds([(x, 1), (y, 1), (x, 1)].into_iter()));
        let parked = pause.reached(1);
        let write = scope.spawn(|| setter.counter_set(x, 1, false));
        let waited =
            until(|| write.is_finished() || has_waiter(&entry), PROGRESS) && !write.is_finished();
        drop(pause);
        let done = finished_in_time(svc, || writer.is_finished() && write.is_finished());
        (
            parked,
            waited,
            done,
            write.join().unwrap(),
            writer.join().unwrap(),
        )
    });
    let (live, replay) = read_before_and_after_restart(node, &dir.0, [x, y]);
    assert_eq!(
        (replies, live, replay),
        (vec![Ok(1), Ok(1), Ok(2)], [2, 1], [2, 1])
    );
    assert_eq!(blocking.try_recv().unwrap(), 0);
    assert_eq!(set.unwrap(), (1, 1));
    assert!(parked && waited && done);
}

fn real_sender(threshold: u32, initial_health: RegionHealth) {
    let dir = fresh_dir("counter-receiver");
    let mut node = start(&dir.0);
    let other_id = named_counter(&mut node, "other");
    let unrelated = named_counter(&mut node, "unrelated");
    let source = fresh_dir("counter-sender");
    let sender = DataService::open(
        DataServiceConfig {
            region_id: 42,
            remote_regions: [("peer".into(), node.srv.bound_addr().to_string())].into(),
            blackout_failure_threshold: threshold,
            ..Default::default()
        },
        Arc::new(
            LocalWalDataLog::open(&source.0, DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
        ),
        Arc::new(MemoryStore::new()),
        Arc::new(SystemClock::new()),
    )
    .unwrap();
    sender.start_serving().unwrap();
    for name in ["c", "other"] {
        sender
            .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "sync", name))
            .unwrap();
    }
    // Match the sender's traversal even when its catalog uses a randomized hash order.
    let entries: Vec<_> = sender
        .catalog
        .read()
        .unwrap()
        .by_id
        .values()
        .cloned()
        .collect();
    let counters: Vec<_> = entries
        .iter()
        .map(|e| match &e.body {
            PrimitiveBody::Counter(c) => c,
            _ => unreachable!(),
        })
        .collect();
    let ids: Vec<_> = entries
        .iter()
        .map(|e| {
            if e.meta.name == "c" {
                node.counter
            } else {
                other_id
            }
        })
        .collect();
    let healthy = initial_health == RegionHealth::Healthy;
    counters[0].add(7).unwrap();
    if healthy {
        counters[1].add(7).unwrap();
    }
    let pool = &sender.remote_regions;
    assert!(pool.set_region_health("peer", initial_health));
    let mut writer = fixture_client(&node.srv);
    let (parked, elapsed, sent, health, dirty, values, forwarded, add) = thread::scope(|scope| {
        let pause = pause_add(node.srv.service(), ids[0]);
        let add = scope.spawn(|| writer.counter_add(ids[0], 1, true));
        let parked = pause.reached(1);
        let start = Instant::now();
        let sent = sender.sync_cross_region_once();
        let elapsed = start.elapsed();
        let health = pool.region_health("peer");
        let dirty = [counters[0].is_dirty(), counters[1].is_dirty()];
        let values = ids
            .iter()
            .map(|&id| {
                node.client
                    .counter_get(id, false)
                    .map_err(|e| e.status_code())
            })
            .collect::<Vec<_>>();
        let forwarded = pool
            .forward_raw("peer", Opcode::CounterGet, 0, &unrelated.to_le_bytes())
            .and_then(|(_, body)| BinReader::new(&body).read_i64())
            .map_err(|e| e.status_code());
        drop(pause);
        (
            parked,
            elapsed,
            sent,
            health,
            dirty,
            values,
            forwarded,
            add.join().unwrap(),
        )
    });
    let retried = sender.sync_cross_region_once();
    let final_values: Vec<_> = ids
        .iter()
        .map(|&id| node.client.counter_get(id, false).unwrap())
        .collect();
    // Remove the deliberately unlogged foreign contributions before comparing with replay.
    for (i, e) in entries.iter().enumerate() {
        if i == 0 || healthy {
            merge(&mut node.client, &e.meta.name, 42, 7, 7).unwrap();
        }
    }
    let live: Vec<_> = ids
        .iter()
        .map(|&id| node.client.counter_get(id, false).unwrap())
        .collect();
    drop(node);
    let mut node = start(&dir.0);
    let replay: Vec<_> = ids
        .iter()
        .map(|&id| node.client.counter_get(id, false).unwrap())
        .collect();
    let expected_health = if healthy {
        RegionHealth::Healthy
    } else {
        RegionHealth::Recovering
    };
    assert_eq!(
        (sent, health, dirty, values, forwarded),
        (
            usize::from(healthy),
            Some(expected_health),
            [true, false],
            vec![Ok(0), Ok(if healthy { 7 } else { 0 })],
            Ok(0)
        ),
        "pass took {elapsed:?}"
    );
    assert!(parked && elapsed < PROGRESS);
    assert_eq!(add.unwrap(), 1);
    assert_eq!(retried, 1);
    assert!(!counters[0].is_dirty() && !counters[1].is_dirty());
    assert_eq!(pool.region_health("peer"), Some(RegionHealth::Healthy));
    assert_eq!(final_values, [8, if healthy { 7 } else { 0 }]);
    assert_eq!((live, replay), (vec![1, 0], vec![1, 0]));
}

#[test]
fn sender_healthy_at_one_failure() {
    real_sender(1, RegionHealth::Healthy);
}

#[test]
fn sender_healthy_at_default_threshold() {
    real_sender(DEFAULT_BLACKOUT_FAILURE_THRESHOLD, RegionHealth::Healthy);
}

#[test]
fn sender_degraded_observes_reachable_peer() {
    real_sender(DEFAULT_BLACKOUT_FAILURE_THRESHOLD, RegionHealth::Degraded);
}
