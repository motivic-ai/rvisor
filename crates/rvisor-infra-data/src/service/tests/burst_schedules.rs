use super::*;
use std::sync::mpsc;
use std::thread;

const PROGRESS: Duration = Duration::from_secs(3);

fn until(condition: impl Fn() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !condition() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(1));
    }
    true
}

// Run a second client's operation at the gate, before the burst continues.
fn at_gate<T: Send + 'static>(
    svc: &DataService,
    target: u64,
    action: impl FnOnce() -> T + Send + 'static,
) -> mpsc::Receiver<T> {
    let (send, recv) = mpsc::channel();
    let action = Mutex::new(Some(action));
    assert!(
        svc.before_burst_or_add_gate
            .set(Box::new(move |id, _| {
                if id == target {
                    let once = action.lock().unwrap().take();
                    if let Some(once) = once {
                        let _ = send.send(once());
                    }
                }
            }))
            .is_ok()
    );
    recv
}

struct Pause {
    arrivals: Arc<AtomicUsize>,
    release: Arc<AtomicBool>,
}

impl Pause {
    fn install(
        svc: &DataService,
        park: impl Fn(u64, bool) -> bool + Send + Sync + 'static,
    ) -> Self {
        let pause = Self {
            arrivals: Arc::default(),
            release: Arc::default(),
        };
        let arrivals = pause.arrivals.clone();
        let release = pause.release.clone();
        assert!(
            svc.before_burst_or_add_gate
                .set(Box::new(move |id, pending| {
                    if park(id, pending) {
                        arrivals.fetch_add(1, Ordering::Release);
                        until(|| release.load(Ordering::Acquire), Duration::from_secs(15));
                    }
                }))
                .is_ok()
        );
        pause
    }

    fn reached(&self, count: usize) -> bool {
        until(|| self.arrivals.load(Ordering::Acquire) == count, PROGRESS)
    }
}

impl Drop for Pause {
    fn drop(&mut self) {
        self.release.store(true, Ordering::Release);
    }
}

fn has_waiter(entry: &ObjectEntry) -> bool {
    entry
        .pending_applies
        .inner
        .try_lock()
        .is_ok_and(|g| g.waiters > 0)
}

fn finished_in_time(svc: &DataService, finished: impl Fn() -> bool) -> bool {
    let done = until(finished, PROGRESS);
    if !done {
        svc.signal_shutdown();
    }
    done
}

#[test]
fn admission_after_a_set_matches_the_reopened_wal() {
    let dir = fresh_dir("burst-set");
    let node = start(dir.path());
    let mut setter = fixture_client(&node.srv);
    let id = node.counter;
    let set = at_gate(node.srv.service(), id, move || {
        setter.counter_set(id, i64::MAX - 1, true)
    });
    let replies = node.pipelined_counter_adds([(id, 1), (id, 1)].into_iter());
    let set = set.try_recv().unwrap().unwrap();
    let values = live_and_reopened(node, dir.path(), [id]);
    eprintln!("admission: set={set:?}, burst={replies:?}, live/reopened={values:?}");
    assert_eq!(set, (0, i64::MAX - 1));
    assert_eq!(
        (replies, values),
        (
            vec![Ok(i64::MAX), Err(StatusCode::BoundViolated)],
            [[Ok(i64::MAX)]; 2]
        )
    );
}

fn burst_adds(svc: &DataService, ids: &[u64]) -> Vec<StatusCode> {
    burst_adds_for(svc, Caller::None, ids)
}

fn burst_adds_for(svc: &DataService, caller: Caller<'_>, ids: &[u64]) -> Vec<StatusCode> {
    let mut frames = Vec::new();
    for (stream, &oid) in (1..).zip(ids) {
        let mut w = BinWriter::new();
        w.write_u64(oid);
        w.write_i64(1);
        frames.push(BufferedBurstFrame {
            hdr: FrameHeader::request(Opcode::CounterAdd, FLAG_DURABLE, stream, w.len() as u32),
            payload: w.into_vec(),
        });
    }
    let mut replies = Vec::new();
    svc.dispatch_durable_burst(1, caller, &mut frames, &mut replies);
    replies
        .into_iter()
        .map(|(_, r)| r.map_or_else(|e| e.status_code(), |_| StatusCode::Ok))
        .collect()
}

fn burst_with_waiting_deletes(opposing: bool) {
    let dir = fresh_dir("burst-delete");
    let mut node = start(dir.path());
    let svc = node.srv.service();
    let a = node.counter;
    let b = node
        .client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "sync", "b"))
        .unwrap()
        .object_id;
    let mut clients = vec![];
    for id in [a, b].into_iter().take(if opposing { 2 } else { 1 }) {
        clients.push((
            id,
            fixture_client(&node.srv),
            svc.lookup_object_unchecked(id).unwrap(),
        ));
    }

    let (parked, waited, done, replies, deleted) = thread::scope(|scope| {
        let pause = Pause::install(svc, move |id, pending| pending && (opposing || id == b));
        let mut writers = vec![scope.spawn(move || {
            if opposing {
                burst_adds(svc, &[a, b])
            } else {
                burst_adds(svc, &[a, b, a])
            }
        })];
        if opposing {
            writers.push(scope.spawn(move || burst_adds(svc, &[b, a])));
        }
        let parked = pause.reached(writers.len());
        let mut deletes = vec![];
        let mut waited = true;
        for (id, mut client, entry) in clients {
            deletes.push(scope.spawn(move || client.delete_object(id)));
            waited &= until(|| has_waiter(&entry), PROGRESS);
        }
        drop(pause);
        let done = finished_in_time(svc, || {
            writers.iter().all(|w| w.is_finished()) && deletes.iter().all(|d| d.is_finished())
        });
        let replies: Vec<_> = writers.into_iter().map(|w| w.join()).collect();
        let deleted: Vec<_> = deletes.into_iter().map(|d| d.join()).collect();
        (parked, waited, done, replies, deleted)
    });
    assert!(parked, "burst did not reach its gate");
    assert!(waited, "delete did not wait on its entry's slot");
    assert!(
        done,
        "burst and delete are waiting for the burst's own apply slot"
    );
    for r in replies {
        let r = r.unwrap();
        assert_eq!(r[0], StatusCode::Ok);
        assert_eq!(r.last(), Some(&StatusCode::NotFound));
        if !opposing {
            assert_eq!(r[1], StatusCode::Ok);
        }
    }
    for d in deleted {
        assert!(d.unwrap().unwrap());
    }
}

#[test]
fn delete_can_finish_between_two_runs_on_its_object() {
    burst_with_waiting_deletes(false);
}

#[test]
fn opposing_bursts_release_slots_before_waiting_on_distinct_gates() {
    burst_with_waiting_deletes(true);
}

#[test]
fn regional_slot_overflow_excludes_only_refused_frames() {
    let dir = fresh_dir("burst-pn");
    let mut node = start(dir.path());
    for value in [i64::MAX, 0, i64::MAX, 0] {
        node.client.counter_set(node.counter, value, true).unwrap();
    }
    // Both PN tallies are u64::MAX - 1, although the visible counter is zero.
    let before = node.log.last_index();
    assert_eq!(
        node.pipelined_adds(&[2, 1, 1]),
        [
            StatusCode::InvalidArgument,
            StatusCode::Ok,
            StatusCode::InvalidArgument,
        ]
    );
    assert_eq!(
        node.pipelined_adds(&[1, 1]),
        [StatusCode::InvalidArgument; 2]
    );
    assert_eq!(node.log.last_index(), before + 1);
    assert_eq!(node.counter(), 1);
    assert_eq!(node.counter_after_restart(dir.path()), 1);
}

#[test]
fn bounded_counter_drains_its_earlier_run_before_admission() {
    let dir = fresh_dir("burst-bound");
    let mut node = start(dir.path());
    let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "sync", "bounded");
    req.consistency = Consistency::Global;
    req.max_val = Some(1);
    let bounded = node.client.create_or_open(&req).unwrap().object_id;
    let c = node
        .client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "sync", "last"))
        .unwrap()
        .object_id;
    let b = node.counter;
    let mut reader = fixture_client(&node.srv);
    let earlier = at_gate(node.srv.service(), c, move || reader.counter_get(b, false));
    let started = Instant::now();
    let replies =
        node.pipelined_counter_adds([(bounded, 1), (b, 1), (bounded, 1), (c, 1)].into_iter());
    assert!(
        started.elapsed() < PROGRESS,
        "counter waited for its own preceding run"
    );
    assert_eq!(earlier.try_recv().unwrap().unwrap(), 1);
    assert_eq!(
        replies,
        [Ok(1), Ok(1), Err(StatusCode::BoundViolated), Ok(1)]
    );
}

#[test]
fn admission_waits_for_another_bursts_pending_add() {
    let dir = fresh_dir("burst-pending");
    let mut node = start(dir.path());
    let svc = node.srv.service();
    let a = node.counter;
    let b = node
        .client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "sync", "b"))
        .unwrap()
        .object_id;
    let entry = svc.lookup_object_unchecked(a).unwrap();
    let (parked, set, waited, done, first, second) = thread::scope(|scope| {
        let pause = Pause::install(svc, move |id, _| id == b);
        let first = scope.spawn(move || burst_adds(svc, &[a, b]));
        let parked = pause.reached(1);
        // The first add owns a fast-path slot. Move A near the limit so the second
        // burst must wait for that slot before validating either frame.
        let set = node.client.counter_set(a, i64::MAX - 1, false);
        let second = scope.spawn(move || burst_adds(svc, &[a, a]));
        let waited =
            until(|| has_waiter(&entry) || second.is_finished(), PROGRESS) && !second.is_finished();
        drop(pause);
        let done = finished_in_time(svc, || first.is_finished() && second.is_finished());
        (parked, set, waited, done, first.join(), second.join())
    });
    assert!(parked);
    assert_eq!(set.unwrap().1, i64::MAX - 1);
    assert!(waited, "second burst admitted against stale applied state");
    assert!(done);
    assert_eq!(first.unwrap(), [StatusCode::Ok; 2]);
    assert_eq!(second.unwrap(), [StatusCode::BoundViolated; 2]);
    assert_eq!(
        node.log.last_index(),
        4,
        "only the first two adds reached the WAL"
    );
}

#[test]
fn bounded_adds_settle_before_a_net_zero_volatile_write() {
    let dir = fresh_dir("burst-volatile");
    let mut node = start(dir.path());
    let b = node.counter;
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "sync", 0);
    req.consistency = Consistency::Global;
    req.max_val = Some(2);
    let a = node.client.create_or_open(&req).unwrap().object_id;
    let mut other = fixture_client(&node.srv);
    let increment = at_gate(node.srv.service(), b, move || {
        other.counter_add(a, 1, false)
    });
    let replies = node.pipelined_counter_adds([(a, 1), (a, 1), (b, 1)].into_iter());
    let increment = increment.try_recv().unwrap();
    if increment.is_ok() {
        node.client.counter_add(a, -1, false).unwrap();
    }
    node.counter = a;
    let live = node.counter();
    let reopened = node.counter_after_restart(dir.path());
    assert_eq!((replies, live, reopened), (vec![Ok(1), Ok(2), Ok(1)], 2, 2));
    assert!(
        matches!(
            increment,
            Err(DataError::BoundViolated {
                current_value: 2,
                ..
            })
        ),
        "{increment:?}"
    );
}

#[test]
fn retired_prepared_entry_cannot_write_to_its_replacement() {
    let dir = fresh_dir("burst-retired");
    let mut node = start(dir.path());
    let mut other = fixture_client(&node.srv);
    let id = node.counter;
    let log = node.log.clone();
    let replacement = at_gate(node.srv.service(), id, move || -> Result<_, DataError> {
        let deleted = other.delete_object(id)?;
        let replacement = other
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "sync", "c"))?
            .object_id;
        Ok((deleted, replacement, log.last_index()))
    });
    let replies = node.pipelined_adds(&[1, 1]);
    let (deleted, replacement, before) = replacement.try_recv().unwrap().unwrap();
    assert!(deleted);
    assert_ne!(id, replacement);
    assert_eq!(replies, [StatusCode::NotFound; 2]);
    assert_eq!(node.log.last_index(), before);
    assert_eq!(node.client.counter_get(replacement, false).unwrap(), 0);
}

#[test]
fn large_deltas_cannot_use_the_small_delta_headroom() {
    let dir = fresh_dir("burst-large");
    let mut node = start(dir.path());
    let before = node.log.last_index();
    assert_eq!(
        node.pipelined_adds(&[i64::MAX, 1]),
        [StatusCode::Ok, StatusCode::BoundViolated]
    );
    assert_eq!(node.log.last_index(), before + 1);
    assert_eq!(node.counter(), i64::MAX);
    assert_eq!(node.counter_after_restart(dir.path()), i64::MAX);
}

#[test]
fn adds_for_one_object_share_a_record() {
    let dir = fresh_dir("burst-coalesce");
    let mut node = start(dir.path());
    let before = node.log.last_index();
    assert_eq!(node.pipelined_adds(&[1, 1]), [StatusCode::Ok; 2]);
    assert_eq!((node.log.last_index(), node.counter()), (before + 1, 2));
}

#[test]
fn a_synchronous_frame_follows_the_run_before_it() {
    let dir = fresh_dir("burst-order");
    let node = start(dir.path());
    let large = crate::counter::MAX_PIPELINED_DELTA + 1;
    assert_eq!(
        node.pipelined_counter_adds([(node.counter, 1), (node.counter, large)].into_iter()),
        [Ok(1), Ok(1 + large)]
    );
}

#[test]
fn failed_sync_leaves_both_near_limit_adds_at_the_applied_value() {
    let dir = fresh_dir("burst-partial-sync");
    let mut node = start(dir.path());
    node.client
        .counter_set(node.counter, i64::MAX - 1, true)
        .unwrap();
    node.log.fail_next_syncs(1);
    let replies = node.pipelined_adds(&[1, 1]);
    let live = node.counter();
    let reopened = node.counter_after_restart(dir.path());
    assert_eq!(
        (replies, live, reopened),
        (
            vec![StatusCode::InternalError; 2],
            i64::MAX - 1,
            i64::MAX - 1
        )
    );
}

fn bounded_counter(node: &mut Node, mut req: CreateOrOpenReq, max: i64) -> u64 {
    req.consistency = Consistency::Global;
    req.max_val = Some(max);
    node.client.create_or_open(&req).unwrap().object_id
}

fn revoke_during_prefix(max: Option<i64>, initial: i64) {
    let dir = fresh_dir("burst-slow-revoke");
    let mut node = start(dir.path());
    let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "sync", "b");
    req.consistency = Consistency::Global;
    req.max_val = max;
    let b = node.client.create_or_open(&req).unwrap().object_id;
    if initial != 0 {
        node.client.counter_set(b, initial, true).unwrap();
    }

    let job = JobId::new(0, 1);
    let (sid, _) = node.client.session_open_fenced(60_000, job, 1, 1).unwrap();
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "sync", sid);
    req.consistency = Consistency::Global;
    let a = node.client.create_or_open(&req).unwrap().object_id;
    let mut other = fixture_client(&node.srv);
    let revoke = at_gate(node.srv.service(), b, move || {
        other.session_open_fenced(60_000, job, 1, 2)?;
        Ok::<_, DataError>(other.counter_get(a, false).map_err(|e| e.status_code()))
    });
    let replies = node.pipelined_counter_adds([(b, 1), (a, 1), (a, 1)].into_iter());
    let revoked = revoke.try_recv().unwrap().unwrap();
    let live = node
        .client
        .counter_get(a, false)
        .map_err(|e| e.status_code());
    let before = node.log.last_index();
    drop(node);
    let mut node = start(dir.path());
    let reopened = node
        .client
        .counter_get(a, false)
        .map_err(|e| e.status_code());
    let after = node.log.last_index();
    let absent = Err(StatusCode::NotFound);
    assert_eq!((revoked, live, reopened), (absent, absent, absent));
    assert_eq!(
        (replies, after),
        (vec![Ok(initial + 1), absent, absent], before)
    );
}

#[test]
fn bounded_prefix_precedes_lookup_of_revoked_counter() {
    revoke_during_prefix(Some(4), 0);
}

#[test]
fn near_limit_prefix_precedes_lookup_of_revoked_counter() {
    revoke_during_prefix(None, i64::MAX / 4 + 1);
}

#[test]
fn bounded_prefix_precedes_lookup_of_new_counter() {
    create_during_prefix();
}

fn create_during_prefix() {
    let dir = fresh_dir("burst-slow-create");
    let mut node = start(dir.path());
    let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "sync", "b");
    req.consistency = Consistency::Global;
    req.max_val = Some(4);
    let b = node.client.create_or_open(&req).unwrap().object_id;
    let a = b + 1;
    let mut other = fixture_client(&node.srv);
    let create = at_gate(node.srv.service(), b, move || {
        other.create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "sync", "a"))
    });
    let replies = node.pipelined_counter_adds([(b, 1), (a, 1)].into_iter());
    assert_eq!(create.try_recv().unwrap().unwrap().object_id, a);
    node.counter = a;
    let live = node.counter();
    let reopened = node.counter_after_restart(dir.path());
    assert_eq!((replies, live, reopened), (vec![Ok(1), Ok(1)], 1, 1));
}

fn start_timed(dir: &Path) -> Node {
    let cfg = DataServiceConfig {
        time_durable_writes: true,
        ..Default::default()
    };
    start_with(dir, cfg, Arc::new(SystemClock::new()))
}

fn while_gate_is_held<R: Send, T>(
    node: &Node,
    id: u64,
    write: impl FnOnce() -> R + Send,
    interleave: impl FnOnce(MutexGuard<'_, DurableGate>) -> T,
) -> (R, T) {
    let svc = node.srv.service();
    let entry = svc.lookup_object_unchecked(id).unwrap();
    let (entered, done, replies, result) = thread::scope(|scope| {
        let gate = entry.durable_gate.lock().unwrap();
        let before = svc.durable_timing().gate_waits;
        let writer = scope.spawn(write);
        let entered = until(|| svc.durable_timing().gate_waits > before, PROGRESS);
        let result = interleave(gate);
        let done = finished_in_time(svc, || writer.is_finished());
        (entered, done, writer.join(), result)
    });
    assert!(entered && done);
    (replies.unwrap(), result)
}

#[test]
fn prefixed_slow_add_settles_before_a_regional_merge() {
    let dir = fresh_dir("burst-prefix-merge");
    let mut node = start_timed(dir.path());
    let x = node.counter;
    let y = node
        .client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "sync", "y"))
        .unwrap()
        .object_id;
    let b = node
        .client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "sync", "b"))
        .unwrap()
        .object_id;
    let merge = |client: &mut DataClient, region_id, pos, neg| {
        client.sync_counter_delta(
            "sync",
            "y",
            region_id,
            &[CounterDeltaSlot {
                region_id,
                pos,
                neg,
            }],
        )
    };
    let high = (i64::MAX / 4 + 1) as u64;
    let max = i64::MAX as u64;
    assert_eq!(merge(&mut node.client, 42, high, 0).unwrap(), high as i64);
    let mut other = fixture_client(&node.srv);
    let merged = at_gate(node.srv.service(), b, move || merge(&mut other, 43, max, 0));
    let mut resetter = fixture_client(&node.srv);
    let (replies, reset) = while_gate_is_held(
        &node,
        x,
        || node.pipelined_counter_adds([(x, 1), (y, 1), (y, -1), (b, 1)].into_iter()),
        |_gate| merge(&mut resetter, 42, high, high),
    );
    assert_eq!(reset.unwrap(), 0);
    assert_eq!(merged.try_recv().unwrap().unwrap(), i64::MAX);
    let cancelled = merge(&mut node.client, 43, max, max).unwrap();
    node.counter = y;
    let live = node.counter();
    let reopened = node.counter_after_restart(dir.path());
    assert_eq!(
        (replies, cancelled, live, reopened),
        (vec![Ok(1), Ok(1), Ok(i64::MAX), Ok(1)], 0, 0, 0)
    );
}

#[test]
fn prefixed_slow_add_precedes_lookup_after_revocation() {
    reset_and_revoke(true);
}

#[test]
fn slow_add_precedes_lookup_after_reset_and_revocation() {
    reset_and_revoke(false);
}

fn reset_and_revoke(prefixed: bool) {
    let dir = fresh_dir("burst-prefix-revoke");
    let mut node = start_timed(dir.path());
    let x = node.counter;
    let job = JobId::new(0, 1);
    let (sid, _) = node.client.session_open_fenced(60_000, job, 1, 1).unwrap();
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "sync", sid);
    req.consistency = Consistency::Global;
    let y = node.client.create_or_open(&req).unwrap().object_id;
    let high = i64::MAX / 4 + 1;
    node.client.counter_set(y, high, false).unwrap();
    let svc = node.srv.service();
    let entry = svc.lookup_object_unchecked(y).unwrap();
    assert!(!entry.logged_in_wal_fast.load(Ordering::Acquire));
    let mut other = fixture_client(&node.srv);
    let adds = [(x, 1), (y, 1), (y, 1)];
    let burst = if prefixed { &adds[..] } else { &adds[1..] };
    let (replies, interleave) = while_gate_is_held(
        &node,
        burst[0].0,
        || node.pipelined_counter_adds(burst.iter().copied()),
        |first_gate| {
            let reset = other.counter_set(y, 0, false)?;
            let (_y_gate, entered) = if prefixed {
                let y_gate = entry.durable_gate.lock().unwrap();
                let before = svc.durable_timing().gate_waits;
                drop(first_gate);
                (
                    y_gate,
                    until(|| svc.durable_timing().gate_waits > before, PROGRESS),
                )
            } else {
                (first_gate, true)
            };
            other.session_open_fenced(60_000, job, 1, 2)?;
            Ok::<_, DataError>((
                reset,
                entered,
                other.counter_get(y, false).map_err(|e| e.status_code()),
            ))
        },
    );
    let absent = Err(StatusCode::NotFound);
    let (reset, entered, revoked) = interleave.unwrap();
    let live = node
        .client
        .counter_get(y, false)
        .map_err(|e| e.status_code());
    drop(node);
    let mut node = start(dir.path());
    let reopened = node
        .client
        .counter_get(y, false)
        .map_err(|e| e.status_code());
    assert!(entered);
    assert_eq!(reset, (high, 0));
    assert_eq!((revoked, live, reopened), (absent, absent, absent));
    if prefixed {
        assert_eq!(replies, [Ok(1), absent, absent]);
    } else {
        assert_eq!(replies, [absent, absent]);
    }
}

#[test]
fn slow_add_precedes_lookup_by_other_kinds_after_delete() {
    delete_before_mixed_frames(false);
}

#[test]
fn prefixed_slow_add_precedes_other_kinds_after_delete() {
    delete_before_mixed_frames(true);
}

fn delete_before_mixed_frames(prefixed: bool) {
    let dir = fresh_dir("burst-delete-wrong-kind");
    let mut node = start_timed(dir.path());
    let x = node.counter;
    let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "sync", "a");
    req.consistency = Consistency::Global;
    req.max_val = (!prefixed).then_some(4);
    let a = node.client.create_or_open(&req).unwrap().object_id;
    let high = i64::MAX / 4 + 1;
    if prefixed {
        node.client.counter_set(a, high, false).unwrap();
    }
    let mut other = fixture_client(&node.srv);
    let replacement = at_gate(node.srv.service(), a, move || {
        let deleted = other.delete_object(a)?;
        let dict = other.create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "sync", "a"))?;
        Ok::<_, DataError>((
            deleted,
            dict.object_id,
            other.counter_get(a, false).map_err(|e| e.status_code()),
        ))
    });
    let frames = [
        Opcode::CounterAdd,
        Opcode::DictPut,
        Opcode::DictDelete,
        Opcode::RingAppend,
        Opcode::QueuePut,
    ]
    .into_iter()
    .map(|opcode| {
        let mut payload = BinWriter::new();
        payload.write_u64(a);
        if opcode == Opcode::CounterAdd {
            payload.write_i64(1);
        } else {
            if opcode == Opcode::QueuePut {
                payload.write_u64(0);
            }
            payload.write_u32(1);
            payload.write_bytes(b"k");
            if opcode == Opcode::DictPut {
                payload.write_bytes(b"v");
            }
        }
        (opcode, payload)
    });
    let replies = if prefixed {
        let mut prefix = BinWriter::new();
        prefix.write_u64(x);
        prefix.write_i64(1);
        let mut burst = vec![(Opcode::CounterAdd, prefix)];
        burst.extend(frames);
        let mut other = fixture_client(&node.srv);
        let (mut replies, reset) = while_gate_is_held(
            &node,
            x,
            || node.pipelined_frames(burst.into_iter()),
            |_gate| other.counter_set(a, 0, false),
        );
        assert_eq!(reset.unwrap(), (high, 0));
        assert_eq!(replies.remove(0), Ok(1i64.to_le_bytes().to_vec()));
        replies
    } else {
        node.pipelined_frames(frames)
    };
    let (deleted, dict, gone) = replacement.try_recv().unwrap().unwrap();
    let live = node
        .client
        .counter_get(a, false)
        .map_err(|e| e.status_code());
    let live_len = node.client.dict_len(dict, false).unwrap();
    drop(node);
    let mut node = start(dir.path());
    let reopened = node
        .client
        .counter_get(a, false)
        .map_err(|e| e.status_code());
    let reopened_len = node.client.dict_len(dict, false).unwrap();
    assert!(deleted);
    assert_ne!(dict, a);
    assert_eq!([gone, live, reopened], [Err(StatusCode::NotFound); 3]);
    assert_eq!((live_len, reopened_len), (0, 0));
    assert_eq!(replies, vec![Err(StatusCode::NotFound); 5]);
}

#[test]
fn bounded_add_rechecks_the_catalog_after_session_revocation() {
    revoke_before_add(false);
}

#[test]
fn bounded_add_observes_revocation_during_its_prefix() {
    revoke_before_add(true);
}

fn revoke_before_add(initially_bounded: bool) {
    let dir = fresh_dir("burst-revoke");
    let mut node = start(dir.path());
    let b = node.counter;
    let job = JobId::new(0, 1);
    let (sid, _) = node.client.session_open_fenced(60_000, job, 1, 1).unwrap();
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "sync", sid);
    req.consistency = Consistency::Global;
    req.max_val = initially_bounded.then_some(3);
    let a = node.client.create_or_open(&req).unwrap().object_id;
    let gate = if initially_bounded { b } else { a };
    let mut other = fixture_client(&node.srv);
    let revoke = at_gate(node.srv.service(), gate, move || {
        if !initially_bounded {
            other.counter_set(a, i64::MAX - 1, false)?;
        }
        other.session_open_fenced(60_000, job, 1, 2)?;
        Ok::<_, DataError>(other.counter_get(a, false).map_err(|e| e.status_code()))
    });
    let streams = (!initially_bounded).then(|| {
        node.srv
            .service()
            .dispatched_add_streams
            .get_or_init(Mutex::default)
    });
    let replies = node.pipelined_counter_adds([(b, 1), (a, 1), (a, 1)].into_iter());
    if let Some(streams) = streams {
        // `apply_session_open_fenced` atomically retires `a` as deleted, so the burst refuses it
        // directly at `durable_gate` without falling back to `dispatch_frame_for_caller`.
        assert_eq!(*streams.lock().unwrap(), [] as [u64; 0]);
    }
    let revoked = revoke.try_recv().unwrap().unwrap();
    let live = node
        .client
        .counter_get(a, false)
        .map_err(|e| e.status_code());
    let before = node.log.last_index();
    drop(node);
    let mut node = start(dir.path());
    let reopened = node
        .client
        .counter_get(a, false)
        .map_err(|e| e.status_code());
    let after = node.log.last_index();
    let absent = Err(StatusCode::NotFound);
    assert_eq!((revoked, live, reopened), (absent, absent, absent));
    assert_eq!((replies, after), (vec![Ok(1), absent, absent], before));
}

#[test]
fn bounded_add_rechecks_shutdown_after_the_first_receipt() {
    let dir = fresh_dir("burst-shutdown");
    let mut node = start(dir.path());
    node.counter = bounded_counter(
        &mut node,
        CreateOrOpenReq::named(ObjectKind::Counter, "sync", "bounded"),
        4,
    );
    let a = node.counter;
    let svc = node.srv.service();
    let log = &node.log;
    let before = log.last_index();
    log.set_bench_sync_delay(Duration::from_millis(300));
    let (replies, appended) = thread::scope(|scope| {
        let stop = scope.spawn(|| {
            let appended = until(|| log.last_index() > before, PROGRESS);
            svc.signal_shutdown();
            appended
        });
        let replies = node.pipelined_counter_adds([(a, 1), (a, 1)].into_iter());
        (replies, stop.join())
    });
    let entry = svc.lookup_object_unchecked(a).unwrap();
    let PrimitiveBody::Counter(counter) = &entry.body else {
        unreachable!()
    };
    let live = counter.get();
    let reopened = node.counter_after_restart(dir.path());
    assert!(appended.unwrap());
    assert_eq!(
        (replies, live, reopened),
        (vec![Ok(1), Err(StatusCode::Draining)], 1, 1)
    );
}

#[test]
fn bounded_add_rechecks_the_callers_grant() {
    expire_before_add(false);
}

#[test]
fn bounded_add_observes_grant_expiry_during_its_prefix() {
    expire_before_add(true);
}

fn expire_before_add(initially_bounded: bool) {
    use rvisor_protocol::{
        Attempt, DATA_GRANT_OP_WRITE, DataGrant, DataGrantEntry, PlacementEpoch,
    };

    let dir = fresh_dir("burst-grant");
    let clock = Arc::new(crate::ManualClock::new(1000));
    let mut node = start_with(dir.path(), DataServiceConfig::default(), clock.clone());
    let b = node.counter;
    let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "sync", "bounded");
    req.consistency = Consistency::Global;
    req.max_val = initially_bounded.then_some(3);
    let a = node.client.create_or_open(&req).unwrap().object_id;
    let gate = if initially_bounded { b } else { a };
    let grant = JobGrant::new(DataGrant {
        kid: 1,
        job_id: JobId::new(0, 1),
        incarnation: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        worker_id: 1,
        not_after_unix_ms: 1000,
        ephemeral_kinds: 0,
        audience: "data".into(),
        namespace: "sync".into(),
        holder: "spiffe://test/worker".into(),
        entries: [b, a]
            .map(|id| DataGrantEntry::new(id, ObjectKind::Counter as u8, DATA_GRANT_OP_WRITE))
            .to_vec(),
    });
    let svc = node.srv.service();
    let mut other = fixture_client(&node.srv);
    let expire = at_gate(svc, gate, move || {
        if !initially_bounded {
            other.counter_set(a, i64::MAX - 1, true)?;
        }
        clock.advance_ms(1);
        Ok::<_, DataError>(())
    });
    let streams = (!initially_bounded).then(|| {
        node.srv
            .service()
            .dispatched_add_streams
            .get_or_init(Mutex::default)
    });
    let replies = burst_adds_for(svc, Caller::Job(&grant), &[b, a, a]);
    if let Some(streams) = streams {
        assert_eq!(*streams.lock().unwrap(), [2, 3]);
    }
    expire.try_recv().unwrap().unwrap();
    node.counter = a;
    let live = node.counter();
    let reopened = node.counter_after_restart(dir.path());
    let expected = if initially_bounded { 0 } else { i64::MAX - 1 };
    assert_eq!(
        (replies, live, reopened),
        (
            vec![
                StatusCode::Ok,
                StatusCode::Unauthorized,
                StatusCode::Unauthorized
            ],
            expected,
            expected
        )
    );
}

#[test]
fn gate_wait_excludes_another_objects_apply() {
    let dir = fresh_dir("burst-timing");
    let mut node = start_timed(dir.path());
    let a = node.counter;
    let b = node
        .client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "sync", "b"))
        .unwrap()
        .object_id;
    let svc = node.srv.service();
    let a_entry = svc.lookup_object_unchecked(a).unwrap();
    let b_entry = svc.lookup_object_unchecked(b).unwrap();
    let before = svc.durable_timing();
    let synced = node.log.synced_token();
    let (parked, held, entered, done, replies) = thread::scope(|scope| {
        let gate = b_entry.durable_gate.lock().unwrap();
        let pause = Pause::install(svc, move |id, _| id == b);
        let writer = scope.spawn(|| burst_adds(svc, &[a, b]));
        let parked = pause.reached(1);
        let queue = a_entry.pending_applies.inner.try_lock().ok();
        let held = queue.is_some();
        drop(pause);
        let entered = until(
            || {
                svc.durable_timing().gate_waits == before.gate_waits + 2
                    && node.log.synced_token() > synced
            },
            PROGRESS,
        );
        drop(gate);
        thread::sleep(Duration::from_millis(250));
        drop(queue);
        let done = finished_in_time(svc, || writer.is_finished());
        (parked, held, entered, done, writer.join())
    });
    let after = svc.durable_timing();
    let wait = Duration::from_nanos(after.gate_wait_ns - before.gate_wait_ns);
    assert!(parked && held && entered && done);
    assert_eq!(replies.unwrap(), [StatusCode::Ok; 2]);
    assert_eq!(after.gate_waits - before.gate_waits, 2);
    assert!(
        !wait.is_zero() && wait < Duration::from_millis(125),
        "gate wait {wait:?}"
    );
}

const H: i64 = i64::MAX / 4;

fn named_counter(node: &mut Node, name: &str) -> u64 {
    node.client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "sync", name))
        .unwrap()
        .object_id
}

fn merge_x(client: &mut DataClient, region_id: u32, pos: u64, neg: u64) -> i64 {
    client
        .sync_counter_delta(
            "sync",
            "c",
            region_id,
            &[CounterDeltaSlot {
                region_id,
                pos,
                neg,
            }],
        )
        .unwrap()
}

fn live_and_reopened<const N: usize>(
    mut node: Node,
    dir: &Path,
    ids: [u64; N],
) -> [[Result<i64, StatusCode>; N]; 2] {
    let read = |client: &mut DataClient| {
        ids.map(|id| client.counter_get(id, false).map_err(|e| e.status_code()))
    };
    let live = read(&mut node.client);
    drop(node.client);
    node.srv.shutdown();
    drop(node.log);
    let mut node = start(dir);
    [live, read(&mut node.client)]
}

#[test]
fn returning_burst_releases_the_slot_a_durable_set_needs() {
    let dir = fresh_dir("burst-durable-set");
    let mut node = start(dir.path());
    let x = node.counter;
    let y = named_counter(&mut node, "y");
    let svc = node.srv.service();
    let entry = svc.lookup_object_unchecked(x).unwrap();
    let mut setter = fixture_client(&node.srv);
    let (set, replies) = thread::scope(|scope| {
        let pause = Pause::install(svc, move |id, pending| id == x && pending);
        let burst =
            scope.spawn(|| node.pipelined_counter_adds([(x, 1), (y, 1), (x, 1)].into_iter()));
        assert!(pause.reached(1));
        let set = scope.spawn(move || setter.counter_set(x, 9, true).map_err(|e| e.status_code()));
        assert!(until(|| has_waiter(&entry), PROGRESS));
        drop(pause);
        (set.join().unwrap(), burst.join().unwrap())
    });
    let values = live_and_reopened(node, dir.path(), [x, y]);
    eprintln!("return to X: set={set:?}, burst={replies:?}, live/reopened={values:?}");
    assert_eq!(
        (set, replies, values),
        (Ok((1, 9)), vec![Ok(1), Ok(1), Ok(10)], [[Ok(10), Ok(1)]; 2])
    );
}

// An unlogged merge can use headroom after admission. The logged add then answers
// Timeout at apply and takes effect when the WAL reopens without the merge.
#[test]
fn lost_headroom_add_times_out_under_a_transient_merge_returns_on_reopen() {
    let dir = fresh_dir("burst-lost-headroom-merge");
    let mut node = start(dir.path());
    let p = node.counter;
    let job = JobId::new(0, 1);
    let (sid, _) = node.client.session_open_fenced(60_000, job, 1, 1).unwrap();
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "sync", sid);
    req.consistency = Consistency::Global;
    let y = node.client.create_or_open(&req).unwrap().object_id;
    let tally = (i64::MAX - H - 1) as u64;
    let other = Mutex::new(fixture_client(&node.srv));
    let first = AtomicBool::new(true);
    assert!(
        node.srv
            .service()
            .before_burst_or_add_gate
            .set(Box::new(move |id, _| {
                if id == p && first.swap(false, Ordering::Relaxed) {
                    assert_eq!(
                        other.lock().unwrap().counter_set(p, H + 1, true).unwrap(),
                        (0, H + 1)
                    );
                } else if id == y {
                    let mut client = other.lock().unwrap();
                    assert_eq!(
                        client.counter_get(y, false).unwrap_err().status_code(),
                        StatusCode::NotFound
                    );
                    assert_eq!(merge_x(&mut client, 42, tally, tally), H + 1);
                }
            }))
            .is_ok()
    );
    let other = Mutex::new(Some(fixture_client(&node.srv)));
    assert!(
        node.log
            .before_append
            .set(Box::new(move |opcode| {
                if opcode == WAL_CMD_COUNTER_ADD
                    && let Some(mut client) = other.lock().unwrap().take()
                {
                    client.session_open_fenced(60_000, job, 1, 2).unwrap();
                    assert_eq!(
                        client.counter_get(y, false).unwrap_err().status_code(),
                        StatusCode::NotFound
                    );
                    assert_eq!(merge_x(&mut client, 42, tally, 0), i64::MAX);
                }
            }))
            .is_ok()
    );
    let replies = node.pipelined_counter_adds([(p, 1), (y, 1)].into_iter());
    let values = live_and_reopened(node, dir.path(), [p, y]);
    eprintln!("lost headroom: burst={replies:?}, live/reopened={values:?}");
    assert_eq!(
        (replies, values),
        (
            vec![Err(StatusCode::Timeout), Err(StatusCode::NotFound)],
            [
                [Ok(H + 1), Err(StatusCode::NotFound)],
                [Ok(H + 2), Err(StatusCode::NotFound)]
            ]
        )
    );
}

fn pending_at_blocking_gate(
    svc: &DataService,
    gate_id: u64,
    earlier: u64,
) -> mpsc::Receiver<usize> {
    let entry = svc.lookup_object_unchecked(earlier).unwrap();
    let (send, recv) = mpsc::channel();
    assert!(
        svc.before_blocking_burst_gate
            .set(Box::new(move |id| {
                if id == gate_id {
                    send.send(entry.pending_applies.pending_count()).unwrap();
                }
            }))
            .is_ok()
    );
    recv
}

#[test]
fn earlier_add_times_out_at_a_busy_gate_returns_on_reopen() {
    let dir = fresh_dir("burst-busy-gate-merge");
    let mut node = start_timed(dir.path());
    let x = node.counter;
    let y = named_counter(&mut node, "y");
    let z = named_counter(&mut node, "z");
    node.client.counter_set(x, H, true).unwrap();
    let svc = node.srv.service();
    let tally = (i64::MAX - H) as u64;
    let mut other = fixture_client(&node.srv);
    let lifted = at_gate(svc, y, move || merge_x(&mut other, 42, tally, 0));
    let blocking = pending_at_blocking_gate(svc, y, x);
    let mut other = fixture_client(&node.srv);
    let (replies, (pending, visible, cancelled)) = while_gate_is_held(
        &node,
        y,
        || node.pipelined_counter_adds([(x, 1), (y, 1), (z, 1), (x, 1)].into_iter()),
        |_gate| {
            let pending = blocking.recv_timeout(PROGRESS).unwrap();
            let visible = other.counter_get(x, false).unwrap();
            (pending, visible, merge_x(&mut other, 42, tally, tally))
        },
    );
    assert_eq!(
        (lifted.try_recv().unwrap(), visible, cancelled),
        (i64::MAX, i64::MAX, H)
    );
    let values = live_and_reopened(node, dir.path(), [x, y, z]);
    eprintln!("busy Y: pending={pending}, burst={replies:?}, live/reopened={values:?}");
    assert_eq!(
        (replies, values),
        (
            vec![Err(StatusCode::Timeout), Ok(1), Ok(1), Ok(H + 1)],
            [[Ok(H + 1), Ok(1), Ok(1)], [Ok(H + 2), Ok(1), Ok(1)]]
        )
    );
}

#[test]
fn last_add_times_out_after_a_busy_gate_returns_on_reopen() {
    let dir = fresh_dir("burst-busy-gate-last");
    let mut node = start_timed(dir.path());
    let x = node.counter;
    let y = named_counter(&mut node, "y");
    let z = named_counter(&mut node, "z");
    let b = named_counter(&mut node, "b");
    node.client.counter_set(x, -H, true).unwrap();
    let svc = node.srv.service();
    let tally = i64::MAX as u64 + H as u64;
    let mut other = fixture_client(&node.srv);
    let lifted = at_gate(svc, b, move || merge_x(&mut other, 43, tally, 0));
    let blocking = pending_at_blocking_gate(svc, y, x);
    let mut other = fixture_client(&node.srv);
    let (replies, (pending, decrement)) = while_gate_is_held(
        &node,
        y,
        || node.pipelined_counter_adds([(x, 1), (y, 1), (z, 1), (x, 1), (b, 1)].into_iter()),
        |_gate| {
            (
                blocking.recv_timeout(PROGRESS).unwrap(),
                merge_x(&mut other, 42, 0, 1),
            )
        },
    );
    assert_eq!(lifted.try_recv().unwrap(), i64::MAX);
    let undo_pos = merge_x(&mut other, 43, tally, tally);
    let undo_neg = merge_x(&mut other, 42, 1, 1);
    let values = live_and_reopened(node, dir.path(), [x, y, z, b]);
    eprintln!(
        "busy Y, then B: pending={pending}, merges={decrement}/{undo_pos}/{undo_neg}, burst={replies:?}, live/reopened={values:?}"
    );
    assert_eq!(
        (replies, values),
        (
            vec![Ok(-H + 1), Ok(1), Ok(1), Err(StatusCode::Timeout), Ok(1)],
            [
                [Ok(-H + 1), Ok(1), Ok(1), Ok(1)],
                [Ok(-H + 2), Ok(1), Ok(1), Ok(1)]
            ]
        )
    );
    assert_eq!((decrement, undo_pos, undo_neg), (-H, -H, -H + 1));
}

#[derive(Clone, Copy, Debug)]
enum VolatileWriter {
    Set,
    Add,
    Cas,
    Merge,
}

fn ordinary_append_window(initial: i64, writer: VolatileWriter) {
    let dir = fresh_dir("ordinary-append-window");
    let mut node = start(dir.path());
    let id = node.counter;
    let mut setter = fixture_client(&node.srv);
    let initial_set = at_gate(node.srv.service(), id, move || {
        setter.counter_set(id, initial, true)
    });
    let mut other = fixture_client(&node.srv);
    let other = Mutex::new(move || -> Result<i64, DataError> {
        match writer {
            VolatileWriter::Set => other.counter_set(id, i64::MAX, false).map(|pair| pair.0),
            VolatileWriter::Add => other.counter_add(id, i64::MAX - initial, false),
            VolatileWriter::Cas => other.counter_cas(id, initial, i64::MAX, false).map(|res| {
                assert!(res.swapped);
                res.current_value
            }),
            VolatileWriter::Merge => Ok(merge_x(&mut other, 42, (i64::MAX - initial) as u64, 0)),
        }
    });
    let (tx, rx) = mpsc::channel();
    assert!(
        node.log
            .before_append
            .set(Box::new(move |opcode| {
                if opcode == WAL_CMD_COUNTER_ADD {
                    let _ = tx.send(other.lock().unwrap()().map_err(|e| e.status_code()));
                }
            }))
            .is_ok()
    );
    let add = node
        .client
        .counter_add(id, 1, true)
        .map_err(|e| e.status_code());
    let other = rx.recv_timeout(PROGRESS).unwrap();
    assert_eq!(
        initial_set.recv_timeout(PROGRESS).unwrap().unwrap(),
        (0, initial)
    );
    match writer {
        VolatileWriter::Set | VolatileWriter::Cas => {
            node.client.counter_set(id, initial, false).unwrap();
        }
        VolatileWriter::Add => {
            node.client
                .counter_add(id, -(i64::MAX - initial), false)
                .unwrap();
        }
        VolatileWriter::Merge => {
            let tally = (i64::MAX - initial) as u64;
            merge_x(&mut node.client, 42, tally, tally);
        }
    }
    let values = live_and_reopened(node, dir.path(), [id]);
    eprintln!("initial={initial}, {writer:?}={other:?}, add={add:?}, live/reopened={values:?}");
    let competing = match writer {
        VolatileWriter::Set => Ok(initial),
        _ => Ok(i64::MAX),
    };
    assert_eq!(
        (add, other, values),
        (
            Err(StatusCode::Timeout),
            competing,
            [[Ok(initial)], [Ok(initial + 1)]]
        )
    );
}

macro_rules! append_window {
    ($name:ident, $initial:expr, $writer:ident) => {
        #[test]
        fn $name() {
            ordinary_append_window($initial, VolatileWriter::$writer);
        }
    };
}
append_window!(serial_append_window_set, H + 1, Set);
append_window!(serial_append_window_add, H + 1, Add);
append_window!(serial_append_window_cas, H + 1, Cas);
append_window!(serial_append_window_merge, H + 1, Merge);
append_window!(pipeline_append_window_set, H, Set);
append_window!(pipeline_append_window_add, H, Add);
append_window!(pipeline_append_window_cas, H, Cas);
append_window!(pipeline_append_window_merge, H, Merge);

fn regional_set_append_window(cas: bool) {
    let dir = fresh_dir("pn-set-window");
    let mut node = start(dir.path());
    let id = node.counter;
    for v in [i64::MAX, 0, i64::MAX, 0] {
        node.client.counter_set(id, v, true).unwrap();
    }
    let other = Mutex::new(fixture_client(&node.srv));
    let (tx, rx) = mpsc::channel();
    assert!(
        node.log
            .before_append
            .set(Box::new(move |opcode| {
                if opcode == WAL_CMD_COUNTER_SET {
                    let _ = tx.send(merge_x(&mut other.lock().unwrap(), 42, 0, 1));
                }
            }))
            .is_ok()
    );
    let write = if cas {
        node.client
            .counter_cas(id, 0, 1, true)
            .map(|r| (r.swapped, r.current_value))
    } else {
        node.client
            .counter_set(id, 1, true)
            .map(|(prev, v)| (prev == 0, v))
    }
    .map_err(|e| e.status_code());
    let merge = rx.recv_timeout(PROGRESS).unwrap();
    let undo = merge_x(&mut node.client, 42, 1, 1);
    let values = live_and_reopened(node, dir.path(), [id]);
    eprintln!("cas={cas}, write={write:?}, merge={merge}, undo={undo}, live/reopened={values:?}");
    assert_eq!(
        (write, merge, undo, values),
        (Err(StatusCode::Timeout), -1, 0, [[Ok(0)], [Ok(1)]])
    );
}

#[test]
fn regional_append_window_set() {
    regional_set_append_window(false);
}

#[test]
fn regional_append_window_cas() {
    regional_set_append_window(true);
}

#[test]
fn replay_without_volatile_headroom_can_refuse_an_acknowledged_add() {
    // This is a successful add that depends on volatile headroom, not #2277.
    let dir = fresh_dir("volatile-headroom");
    let mut node = start(dir.path());
    let id = bounded_counter(
        &mut node,
        CreateOrOpenReq::named(ObjectKind::Counter, "sync", "limit"),
        10,
    );
    assert_eq!(node.client.counter_set(id, 10, true).unwrap(), (0, 10));
    assert_eq!(node.client.counter_add(id, -5, false).unwrap(), 5);
    assert_eq!(node.client.counter_add(id, 3, true).unwrap(), 8);
    assert_eq!(
        live_and_reopened(node, dir.path(), [id]),
        [[Ok(8)], [Ok(10)]]
    );
}

#[test]
fn regional_recovery_preserves_the_add_acknowledged_after_reopen() {
    // The second delta is past what the pipelined add admits, so it takes the serial arm.
    for delta in [100, (1 << 36) + 1] {
        acknowledged_add_survives_regional_recovery(delta);
    }
}

fn acknowledged_add_survives_regional_recovery(delta: i64) {
    let dir = fresh_dir("pn-reuse");
    let start_region = |name: &str, region_id, peer: &str| {
        let dir = dir.path();
        let cfg = DataServiceConfig {
            region_name: name.into(),
            region_id,
            remote_regions: HashMap::from([(
                peer.into(),
                format!("unix://{}", dir.join(peer).display()),
            )]),
            ..Default::default()
        };
        let log = Arc::new(
            LocalWalDataLog::open(
                dir.join(format!("{name}-wal")),
                DurabilityMode::WalFdatasyncGroupCommit,
            )
            .unwrap(),
        );
        let service = Arc::new(
            DataService::open(
                cfg,
                log.clone(),
                Arc::new(MemoryStore::new()),
                Arc::new(SystemClock::new()),
            )
            .unwrap(),
        );
        let srv = DataServer::bind(ListenEndpoint::Unix(dir.join(name)), service)
            .unwrap()
            .with_reaper(false)
            .with_shutdown_timeout(PROGRESS)
            .spawn();
        let mut client = fixture_client(&srv);
        let counter = client
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "sync", "c"))
            .unwrap()
            .object_id;
        Node {
            log,
            srv,
            client,
            counter,
        }
    };
    let mut west = start_region("west", 2, "east");
    let mut east = start_region("east", 1, "west");
    let svc = Arc::downgrade(east.srv.service());
    let (tx, rx) = mpsc::channel();
    assert!(
        east.log
            .before_append
            .set(Box::new(move |op| {
                if op == WAL_CMD_COUNTER_ADD {
                    let _ = tx.send(svc.upgrade().unwrap().sync_cross_region_once());
                }
            }))
            .is_ok()
    );
    east.log.fail_next_syncs(1);
    let failed = east
        .client
        .counter_add(east.counter, delta, true)
        .map_err(|e| e.status_code());
    let early_pass = rx.recv_timeout(PROGRESS).unwrap();
    let early = (east.counter(), west.counter());
    drop(east.client);
    east.srv.shutdown();
    drop(east.log);

    let mut east = start_region("east", 1, "west");
    let reopened = east.counter();
    let confirmed = east.client.counter_add(east.counter, 1, true).unwrap();
    let forward = east.srv.service().sync_cross_region_once();
    west.srv
        .service()
        .set_remote_region_health("east", RegionHealth::Recovering);
    let back = west.srv.service().sync_cross_region_once();
    let final_pair = (east.counter(), west.counter());
    let health = west.srv.service().remote_region_health("east");
    eprintln!(
        "+{delta}={failed:?}, early pass={early_pass}, east/west={early:?}, reopened={reopened}, +1={confirmed}, passes={forward}/{back}, east/west={final_pair:?}, health={health:?}"
    );
    assert_eq!(
        (reopened, confirmed, forward, back, health),
        (0, 1, 1, 1, Some(RegionHealth::Healthy))
    );
    assert!(
        [(1, 1), (delta + 1, delta + 1)].contains(&final_pair),
        "missing acknowledged +1: {final_pair:?}"
    );
}

#[test]
fn refusal_before_append_leaves_the_log_at_its_last_index() {
    let dir = fresh_dir("counter-before-append");
    let mut node = start(dir.path());
    let id = node.counter;
    node.client.counter_set(id, i64::MAX, true).unwrap();
    let before = node.log.last_index();
    let single = node.client.counter_add(id, 1, true).unwrap_err();
    assert_eq!(single.status_code(), StatusCode::BoundViolated);
    assert_eq!(node.log.last_index(), before);
    let burst = node.pipelined_counter_adds([(id, 1), (id, 1)].into_iter());
    assert_eq!(burst, [Err(StatusCode::BoundViolated); 2]);
    assert_eq!(node.log.last_index(), before);
    let cas = node.client.counter_cas(id, 0, 1, true).unwrap();
    assert_eq!((cas.swapped, cas.current_value), (false, i64::MAX));
    assert_eq!(node.log.last_index(), before);
    assert_eq!(
        live_and_reopened(node, dir.path(), [id]),
        [[Ok(i64::MAX)]; 2]
    );
}

#[test]
fn coalesced_adds_keep_their_replies_around_a_logged_timeout() {
    let dir = fresh_dir("counter-burst-timeout");
    let mut node = start(dir.path());
    let id = node.counter;
    let tally = (i64::MAX - 2) as u64;
    let other = Mutex::new(Some(fixture_client(&node.srv)));
    let (tx, rx) = mpsc::channel();
    assert!(
        node.log
            .before_append
            .set(Box::new(move |op| {
                if op == WAL_CMD_COUNTER_ADD
                    && let Some(mut client) = other.lock().unwrap().take()
                {
                    let _ = tx.send(merge_x(&mut client, 42, tally, 0));
                }
            }))
            .is_ok()
    );
    let before = node.log.last_index();
    let replies = node.pipelined_counter_adds([(id, 1), (id, 2), (id, 1)].into_iter());
    let after = node.log.last_index();
    let lifted = rx.recv_timeout(PROGRESS).unwrap();
    let cancelled = merge_x(&mut node.client, 42, tally, tally);
    let later = node.client.counter_add(id, 4, true).unwrap();
    let values = live_and_reopened(node, dir.path(), [id]);
    assert_eq!(
        (after, lifted, cancelled, later),
        (before + 1, i64::MAX - 2, 2, 6)
    );
    assert_eq!(values, [[Ok(6)], [Ok(8)]]);
    assert_eq!(
        replies,
        [Ok(i64::MAX - 1), Err(StatusCode::Timeout), Ok(i64::MAX)]
    );
}

#[test]
fn logged_timeout_can_still_lack_headroom_on_reopen() {
    let dir = fresh_dir("counter-timeout-at-bound");
    let mut node = start(dir.path());
    let id = bounded_counter(
        &mut node,
        CreateOrOpenReq::named(ObjectKind::Counter, "sync", "full"),
        10,
    );
    assert_eq!(node.client.counter_set(id, 10, true).unwrap(), (0, 10));
    assert_eq!(node.client.counter_set(id, 9, false).unwrap(), (10, 9));
    let other = Mutex::new(fixture_client(&node.srv));
    let (tx, rx) = mpsc::channel();
    assert!(
        node.log
            .before_append
            .set(Box::new(move |op| {
                if op == WAL_CMD_COUNTER_ADD {
                    let _ = tx.send(other.lock().unwrap().counter_set(id, 10, false));
                }
            }))
            .is_ok()
    );
    let before = node.log.last_index();
    let add = node.client.counter_add(id, 1, true).unwrap_err();
    assert_eq!(rx.recv_timeout(PROGRESS).unwrap().unwrap(), (9, 10));
    assert_eq!(node.log.last_index(), before + 1);
    assert_eq!(live_and_reopened(node, dir.path(), [id]), [[Ok(10)]; 2]);
    assert_eq!(add.status_code(), StatusCode::Timeout);
}

#[test]
fn buffered_mid_batch_failure_truncates_prefix_and_answers_internal_error() {
    let dir = fresh_dir("buffered-batch-truncate");
    let mut node = start_with_mode(
        dir.path(),
        DurabilityMode::WalBuffered,
        DataServiceConfig::default(),
        Arc::new(SystemClock::new()),
    );
    node.log.fail_buffered_write_after(1, false);
    let replies = node.pipelined_adds(&[5, -1]);
    let live = node.counter();
    let reopened = node.counter_after_restart(dir.path());
    assert_eq!(
        (replies, live, reopened),
        (vec![StatusCode::InternalError; 2], 0, 0)
    );
}

#[test]
fn buffered_mid_batch_failure_when_truncate_fails_answers_prefix_timeout() {
    let dir = fresh_dir("buffered-batch-truncate-fail");
    let mut node = start_with_mode(
        dir.path(),
        DurabilityMode::WalBuffered,
        DataServiceConfig::default(),
        Arc::new(SystemClock::new()),
    );
    node.log.fail_buffered_write_after(1, true);
    let replies = node.pipelined_adds(&[3, 2, -1]);
    let live = node.counter();
    let reopened = node.counter_after_restart(dir.path());
    assert_eq!(
        (replies, live, reopened),
        (
            vec![
                StatusCode::Timeout,
                StatusCode::Timeout,
                StatusCode::InternalError,
            ],
            0,
            5,
        )
    );
}

#[test]
fn kind_mismatch_behind_fast_counter_add_becomes_not_found_after_delete() {
    let dir = fresh_dir("burst-kind-mismatch-delete");
    let mut node = start(dir.path());
    let id = named_counter(&mut node, "victim");
    let mut other = fixture_client(&node.srv);
    let replaced = at_gate(node.srv.service(), id, move || {
        assert!(other.delete_object(id)?);
        let dict_id = other
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "sync", "victim"))?
            .object_id;
        Ok::<_, DataError>(dict_id)
    });

    let mut add = BinWriter::with_capacity(16);
    add.write_u64(id);
    add.write_i64(1);

    let mut dict_put = BinWriter::with_capacity(32);
    dict_put.write_u64(id);
    dict_put.write_u32(1);
    dict_put.write_bytes(b"k");
    dict_put.write_bytes(b"v");

    let mut dict_del = BinWriter::with_capacity(24);
    dict_del.write_u64(id);
    dict_del.write_u32(1);
    dict_del.write_bytes(b"k");

    let mut ring_append = BinWriter::with_capacity(24);
    ring_append.write_u64(id);
    ring_append.write_u32(1);
    ring_append.write_bytes(b"v");

    let mut queue_put = BinWriter::with_capacity(32);
    queue_put.write_u64(id);
    queue_put.write_u64(0);
    queue_put.write_u32(1);
    queue_put.write_bytes(b"v");

    let replies: Vec<Result<(), StatusCode>> = node
        .pipelined_frames(
            [
                (Opcode::CounterAdd, add),
                (Opcode::DictPut, dict_put),
                (Opcode::DictDelete, dict_del),
                (Opcode::RingAppend, ring_append),
                (Opcode::QueuePut, queue_put),
            ]
            .into_iter(),
        )
        .into_iter()
        .map(|r| r.map(|_| ()))
        .collect();
    let dict_id = replaced.try_recv().unwrap().unwrap();
    assert_ne!(dict_id, id);
    assert_eq!(replies, vec![Err(StatusCode::NotFound); 5]);

    let live_old = node
        .client
        .counter_get(id, false)
        .map_err(|e| e.status_code());
    let live_dict = node.client.dict_len(dict_id, false).unwrap();
    drop(node.client);
    node.srv.shutdown();
    drop(node.log);

    let mut reopened = start(dir.path());
    let reopened_old = reopened
        .client
        .counter_get(id, false)
        .map_err(|e| e.status_code());
    let reopened_dict = reopened.client.dict_len(dict_id, false).unwrap();
    assert_eq!(
        (live_old, reopened_old, live_dict, reopened_dict),
        (Err(StatusCode::NotFound), Err(StatusCode::NotFound), 0, 0)
    );
}

#[test]
fn not_found_behind_pending_run_sees_concurrently_created_object() {
    let dir = fresh_dir("burst-not-found-create");
    let node = start(dir.path());
    let p = node.counter;
    let a = p + 1;
    let h = i64::MAX / 4 + 1;

    let mut setter = fixture_client(&node.srv);
    let set = at_gate(node.srv.service(), p, move || {
        setter.counter_set(p, h, true)
    });

    let creator = Mutex::new(Some(fixture_client(&node.srv)));
    let (tx, rx) = mpsc::channel();
    assert!(
        node.log
            .before_append
            .set(Box::new(move |op| {
                if op == WAL_CMD_COUNTER_ADD
                    && let Some(mut client) = creator.lock().unwrap().take()
                {
                    let res = (|| -> Result<(u64, i64, i64), DataError> {
                        let created = client
                            .create_or_open(&CreateOrOpenReq::named(
                                ObjectKind::Counter,
                                "sync",
                                "a",
                            ))?
                            .object_id;
                        let a_val = client.counter_get(created, false)?;
                        let p_val = client.counter_get(p, false)?;
                        Ok((created, a_val, p_val))
                    })();
                    let _ = tx.send(res);
                }
            }))
            .is_ok()
    );

    let replies = node.pipelined_counter_adds([(p, 1), (p, 1), (a, 1), (a, 1)].into_iter());
    let set = set.try_recv().unwrap().unwrap();
    let created = rx.recv_timeout(PROGRESS).unwrap().unwrap();
    let values = live_and_reopened(node, dir.path(), [p, a]);

    assert_eq!(set, (0, h));
    assert_eq!(created, (a, 0, h));
    assert_eq!(replies, vec![Ok(h + 1), Ok(h + 2), Ok(1), Ok(2)]);
    assert_eq!(values, [[Ok(h + 2), Ok(2)]; 2]);
}
