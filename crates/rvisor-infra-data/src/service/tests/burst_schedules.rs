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
    fn new() -> (Self, impl Fn() + Send + Sync + 'static) {
        let pause = Self {
            arrivals: Arc::default(),
            release: Arc::default(),
        };
        let arrivals = pause.arrivals.clone();
        let release = pause.release.clone();
        (pause, move || {
            arrivals.fetch_add(1, Ordering::Release);
            until(|| release.load(Ordering::Acquire), Duration::from_secs(15));
        })
    }

    fn install(
        svc: &DataService,
        park: impl Fn(u64, bool) -> bool + Send + Sync + 'static,
    ) -> Self {
        let (pause, wait) = Self::new();
        assert!(
            svc.before_burst_or_add_gate
                .set(Box::new(move |id, pending| {
                    if park(id, pending) {
                        wait();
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
    let mut node = start(&dir.0);
    let mut setter = fixture_client(&node.srv);
    let id = node.counter;
    let set = at_gate(node.srv.service(), id, move || {
        setter.counter_set(id, i64::MAX - 1, true)
    });
    let replies = node.pipelined_adds(&[1, 1]);
    assert_eq!(set.try_recv().unwrap().unwrap().1, i64::MAX - 1);
    assert_eq!(replies, [StatusCode::Ok, StatusCode::BoundViolated]);
    assert_eq!(node.counter(), i64::MAX);
    assert_eq!(node.counter_after_restart(&dir.0), i64::MAX);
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
    let mut node = start(&dir.0);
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
    let mut node = start(&dir.0);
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
    assert_eq!(node.counter_after_restart(&dir.0), 1);
}

#[test]
fn bounded_counter_drains_its_earlier_run_before_admission() {
    let dir = fresh_dir("burst-bound");
    let mut node = start(&dir.0);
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
    let mut node = start(&dir.0);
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
    let mut node = start(&dir.0);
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
    let reopened = node.counter_after_restart(&dir.0);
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
    let mut node = start(&dir.0);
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
    let mut node = start(&dir.0);
    let before = node.log.last_index();
    assert_eq!(
        node.pipelined_adds(&[i64::MAX, 1]),
        [StatusCode::Ok, StatusCode::BoundViolated]
    );
    assert_eq!(node.log.last_index(), before + 1);
    assert_eq!(node.counter(), i64::MAX);
    assert_eq!(node.counter_after_restart(&dir.0), i64::MAX);
}

#[test]
fn adds_for_one_object_share_a_record() {
    let dir = fresh_dir("burst-coalesce");
    let mut node = start(&dir.0);
    let before = node.log.last_index();
    assert_eq!(node.pipelined_adds(&[1, 1]), [StatusCode::Ok; 2]);
    assert_eq!((node.log.last_index(), node.counter()), (before + 1, 2));
}

#[test]
fn a_synchronous_frame_follows_the_run_before_it() {
    let dir = fresh_dir("burst-order");
    let node = start(&dir.0);
    let large = crate::counter::MAX_PIPELINED_DELTA + 1;
    assert_eq!(
        node.pipelined_counter_adds([(node.counter, 1), (node.counter, large)].into_iter()),
        [Ok(1), Ok(1 + large)]
    );
}

#[test]
fn failed_sync_leaves_both_near_limit_adds_at_the_applied_value() {
    let dir = fresh_dir("burst-partial-sync");
    let mut node = start(&dir.0);
    node.client
        .counter_set(node.counter, i64::MAX - 1, true)
        .unwrap();
    node.log.fail_next_syncs(1);
    let replies = node.pipelined_adds(&[1, 1]);
    let live = node.counter();
    let reopened = node.counter_after_restart(&dir.0);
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
    let mut node = start(&dir.0);
    let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "sync", "b");
    req.consistency = Consistency::Global;
    req.max_val = max;
    let b = node.client.create_or_open(&req).unwrap().object_id;
    if initial != 0 {
        node.client.counter_set(b, initial, true).unwrap();
    }

    let job = JobId::new(0, 1);
    let (sid, _) = node.client.session_open_fenced(60_000, job, 1).unwrap();
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "sync", sid);
    req.consistency = Consistency::Global;
    let a = node.client.create_or_open(&req).unwrap().object_id;
    let mut other = fixture_client(&node.srv);
    let revoke = at_gate(node.srv.service(), b, move || {
        other.session_open_fenced(60_000, job, 2)?;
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
    let mut node = start(&dir.0);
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
    let mut node = start(&dir.0);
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
    let reopened = node.counter_after_restart(&dir.0);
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

const H: i64 = i64::MAX / 4;

fn named_counter(node: &mut Node, name: &str) -> u64 {
    node.client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "sync", name))
        .unwrap()
        .object_id
}

fn merge(
    client: &mut DataClient,
    name: &str,
    region_id: u32,
    pos: u64,
    neg: u64,
) -> Result<i64, DataError> {
    client.sync_counter_delta(
        "sync",
        name,
        region_id,
        &[CounterDeltaSlot {
            region_id,
            pos,
            neg,
        }],
    )
}

fn pending_at_blocking_gate(
    svc: &DataService,
    gate_id: u64,
    earlier: &Arc<ObjectEntry>,
) -> mpsc::Receiver<usize> {
    let (send, recv) = mpsc::channel();
    let earlier = Arc::clone(earlier);
    assert!(
        svc.before_blocking_burst_gate
            .set(Box::new(move |id| {
                if id == gate_id {
                    let _ = send.send(earlier.pending_applies.pending_count());
                }
            }))
            .is_ok()
    );
    recv
}

// Wait for positive evidence of contention (or an early reply on a broken implementation)
// before allowing the writer to apply. The merge client owns no burst receipts.
fn merge_during_pause(
    svc: &DataService,
    pause: Pause,
    is_waiting: impl Fn() -> bool,
    request: impl FnOnce() -> Result<i64, DataError> + Send,
) -> (bool, Result<i64, DataError>) {
    thread::scope(|scope| {
        let merger = scope.spawn(request);
        let waiting =
            until(|| is_waiting() || merger.is_finished(), PROGRESS) && !merger.is_finished();
        drop(pause);
        let done = finished_in_time(svc, || merger.is_finished());
        let reply = merger.join().unwrap();
        (waiting && done, reply)
    })
}

#[test]
fn lost_headroom_serial_add_precedes_merge() {
    add_precedes_merge(AddSchedule::LostHeadroom);
}

#[test]
fn ordinary_serial_add_precedes_merge() {
    add_precedes_merge(AddSchedule::Serial);
}

#[test]
fn ordinary_pipelined_add_precedes_merge() {
    add_precedes_merge(AddSchedule::Pipelined);
}

enum AddSchedule {
    LostHeadroom,
    Serial,
    Pipelined,
}

fn add_precedes_merge(schedule: AddSchedule) {
    let dir = fresh_dir("serial-add-merge");
    let mut node = start_timed(&dir.0);
    let p = node.counter;
    let svc = node.srv.service();
    let job = JobId::new(0, 1);
    let mut other = fixture_client(&node.srv);
    let mut writer = fixture_client(&node.srv);
    let initial = if matches!(schedule, AddSchedule::Pipelined) {
        H
    } else {
        H + 1
    };
    let (y, set) = if matches!(schedule, AddSchedule::LostHeadroom) {
        let (sid, _) = node.client.session_open_fenced(60_000, job, 1).unwrap();
        let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "sync", sid);
        req.consistency = Consistency::Global;
        let y = node.client.create_or_open(&req).unwrap().object_id;
        let mut setter = fixture_client(&node.srv);
        let set = at_gate(svc, p, move || setter.counter_set(p, H + 1, true));
        (Some(y), Some(set))
    } else {
        node.client.counter_set(p, initial, true).unwrap();
        (None, None)
    };
    let (pause, wait) = Pause::new();
    assert!(
        svc.before_ordinary_add_apply
            .set(Box::new(move |id| {
                if id == p {
                    wait();
                }
            }))
            .is_ok()
    );
    let entry = svc.lookup_object_unchecked(p).unwrap();
    let tally = (i64::MAX - initial) as u64;
    let (parked, waiting, merged, absent, replies) = thread::scope(|scope| {
        let add = scope.spawn(|| match y {
            Some(y) => node.pipelined_counter_adds([(p, 1), (y, 1)].into_iter()),
            None => vec![writer.counter_add(p, 1, true).map_err(|e| e.status_code())],
        });
        let parked = pause.reached(1);
        let absent = y.map(|y| {
            other.session_open_fenced(60_000, job, 2)?;
            Ok::<_, DataError>(other.counter_get(y, false).map_err(|e| e.status_code()))
        });
        let before = svc.durable_timing().gate_waits;
        let (waiting, merged) = merge_during_pause(
            svc,
            pause,
            || match schedule {
                AddSchedule::Pipelined => has_waiter(&entry),
                _ => svc.durable_timing().gate_waits > before,
            },
            || merge(&mut other, "c", 42, tally, 0),
        );
        (parked, waiting, merged, absent, add.join().unwrap())
    });
    let cancelled = merge(&mut other, "c", 42, tally, tally).unwrap();
    let live = node.counter();
    let reopened = node.counter_after_restart(&dir.0);
    if let Some(set) = set {
        assert_eq!(set.try_recv().unwrap().unwrap(), (0, H + 1));
        assert_eq!(absent.unwrap().unwrap(), Err(StatusCode::NotFound));
    }
    let expected = initial + 1;
    assert_eq!(merged.unwrap(), i64::MAX);
    assert_eq!(
        (replies[0], live, reopened),
        (Ok(expected), expected, expected),
        "all replies {replies:?}"
    );
    assert_eq!(cancelled, expected);
    assert!(parked && waiting);
}

#[test]
fn busy_gate_drain_precedes_merge() {
    let dir = fresh_dir("busy-gate-merge");
    let mut node = start_timed(&dir.0);
    let x = node.counter;
    let y = named_counter(&mut node, "y");
    let z = named_counter(&mut node, "z");
    node.client.counter_set(x, H, true).unwrap();
    let svc = node.srv.service();
    let entry = svc.lookup_object_unchecked(x).unwrap();
    let mut other = fixture_client(&node.srv);
    let blocking = pending_at_blocking_gate(svc, y, &entry);
    let pause = Pause::install(svc, move |id, pending| id == y && pending);
    let tally = (i64::MAX - H) as u64;
    let (replies, (parked, waiting, merged, drained, visible, cancelled)) = while_gate_is_held(
        &node,
        y,
        || node.pipelined_counter_adds([(x, 1), (y, 1), (z, 1), (x, 1)].into_iter()),
        |_gate| {
            let parked = pause.reached(1);
            let (waiting, merged) = merge_during_pause(
                svc,
                pause,
                || has_waiter(&entry),
                || merge(&mut other, "c", 42, tally, 0),
            );
            let drained = blocking.recv_timeout(PROGRESS);
            let visible = other.counter_get(x, false);
            let cancelled = merge(&mut other, "c", 42, tally, tally);
            (parked, waiting, merged, drained, visible, cancelled)
        },
    );
    let live = node.counter();
    let reopened = node.counter_after_restart(&dir.0);
    assert_eq!(
        (replies, live, reopened),
        (vec![Ok(H + 1), Ok(1), Ok(1), Ok(H + 2)], H + 2, H + 2)
    );
    assert_eq!((merged.unwrap(), visible.unwrap()), (i64::MAX, i64::MAX));
    assert_eq!(cancelled.unwrap(), H + 1);
    assert_eq!(drained.unwrap(), 0);
    assert!(parked && waiting);
}

#[test]
fn last_pipelined_add_precedes_merge() {
    let dir = fresh_dir("last-add-merge");
    let mut node = start_timed(&dir.0);
    let x = node.counter;
    let y = named_counter(&mut node, "y");
    let z = named_counter(&mut node, "z");
    let b = named_counter(&mut node, "b");
    node.client.counter_set(x, -H, true).unwrap();
    let svc = node.srv.service();
    let entry = svc.lookup_object_unchecked(x).unwrap();
    let pause = Pause::install(svc, move |id, pending| id == b && pending);
    let mut other = fixture_client(&node.srv);
    let tally = i64::MAX as u64 + H as u64;
    let blocking = pending_at_blocking_gate(svc, y, &entry);
    let (replies, (drained, decrement, parked, waiting, merged)) = while_gate_is_held(
        &node,
        y,
        || node.pipelined_counter_adds([(x, 1), (y, 1), (z, 1), (x, 1), (b, 1)].into_iter()),
        |gate| {
            let drained = blocking.recv_timeout(PROGRESS);
            let decrement = merge(&mut other, "c", 42, 0, 1);
            drop(gate);
            let parked = pause.reached(1);
            let (waiting, merged) = merge_during_pause(
                svc,
                pause,
                || has_waiter(&entry),
                || merge(&mut other, "c", 43, tally, 0),
            );
            (drained, decrement, parked, waiting, merged)
        },
    );
    let undo_pos = merge(&mut other, "c", 43, tally, tally).unwrap();
    let undo_neg = merge(&mut other, "c", 42, 1, 1).unwrap();
    let live = node.counter();
    let reopened = node.counter_after_restart(&dir.0);
    let expected = vec![Ok(-H + 1), Ok(1), Ok(1), Ok(-H + 1), Ok(1)];
    assert_eq!((replies, live, reopened), (expected, -H + 2, -H + 2));
    assert_eq!((decrement.unwrap(), merged.unwrap()), (-H, i64::MAX));
    assert_eq!((undo_pos, undo_neg), (-H + 1, -H + 2));
    assert_eq!(drained.unwrap(), 0);
    assert!(parked && waiting);
}

#[test]
fn merge_timeout_and_retry_while_a_burst_returns_to_its_gate() {
    let dir = fresh_dir("merge-timeout-retry");
    let mut node = start(&dir.0);
    let x = node.counter;
    let y = named_counter(&mut node, "y");
    let svc = node.srv.service();
    let entry = svc.lookup_object_unchecked(x).unwrap();
    let blocking = pending_at_blocking_gate(svc, x, &entry);
    let pause = Pause::install(svc, move |id, pending| id == x && pending);
    let mut other = fixture_client(&node.srv);
    let (parked, first, elapsed, before_retry, waiting, retried, replies) =
        thread::scope(|scope| {
            let writer =
                scope.spawn(|| node.pipelined_counter_adds([(x, 1), (y, 1), (x, 1)].into_iter()));
            let parked = pause.reached(1);
            let started = Instant::now();
            let first = merge(&mut other, "c", 42, 1, 0).map_err(|e| e.status_code());
            let elapsed = started.elapsed();
            let before_retry = other.counter_get(x, false);
            let (waiting, retried) = merge_during_pause(
                svc,
                pause,
                || has_waiter(&entry),
                || merge(&mut other, "c", 42, 1, 0),
            );
            (
                parked,
                first,
                elapsed,
                before_retry,
                waiting,
                retried,
                writer.join().unwrap(),
            )
        });
    let repeated = merge(&mut other, "c", 42, 1, 0).unwrap();
    let cancelled = merge(&mut other, "c", 42, 1, 1).unwrap();
    let live = node.counter();
    let reopened = node.counter_after_restart(&dir.0);
    assert_eq!(
        (first, before_retry.unwrap()),
        (Err(StatusCode::Timeout), 0)
    );
    assert_eq!(replies, [Ok(1), Ok(1), Ok(3)]);
    assert_eq!((retried.unwrap(), repeated, cancelled), (2, 3, 2));
    assert_eq!((live, reopened), (2, 2));
    assert_eq!(blocking.try_recv().unwrap(), 0);
    assert!(parked && waiting && elapsed >= Duration::from_secs(5));
}

#[test]
fn prefixed_slow_add_settles_before_a_regional_merge() {
    let dir = fresh_dir("burst-prefix-merge");
    let mut node = start_timed(&dir.0);
    let x = node.counter;
    let y = named_counter(&mut node, "y");
    let b = named_counter(&mut node, "b");
    let high = (H + 1) as u64;
    let max = i64::MAX as u64;
    assert_eq!(
        merge(&mut node.client, "y", 42, high, 0).unwrap(),
        high as i64
    );
    let svc = node.srv.service();
    let entry = svc.lookup_object_unchecked(y).unwrap();
    let pause = Pause::install(svc, move |id, pending| id == b && pending);
    let mut other = fixture_client(&node.srv);
    let (replies, (reset, parked, before_merge, waiting, merged)) = while_gate_is_held(
        &node,
        x,
        || node.pipelined_counter_adds([(x, 1), (y, 1), (y, -1), (b, 1)].into_iter()),
        |gate| {
            let reset = merge(&mut other, "y", 42, high, high);
            drop(gate);
            let parked = pause.reached(1);
            let before_merge = other.counter_get(y, false);
            let (waiting, merged) = merge_during_pause(
                svc,
                pause,
                || has_waiter(&entry),
                || merge(&mut other, "y", 43, max, 0),
            );
            (reset, parked, before_merge, waiting, merged)
        },
    );
    assert!(parked && waiting);
    assert_eq!(before_merge.unwrap(), 1);
    assert_eq!(reset.unwrap(), 0);
    assert_eq!(merged.unwrap(), i64::MAX);
    let cancelled = merge(&mut node.client, "y", 43, max, max).unwrap();
    node.counter = y;
    let live = node.counter();
    let reopened = node.counter_after_restart(&dir.0);
    assert_eq!(
        (replies, cancelled, live, reopened),
        (vec![Ok(1), Ok(1), Ok(0), Ok(1)], 0, 0, 0)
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
    let mut node = start_timed(&dir.0);
    let x = node.counter;
    let job = JobId::new(0, 1);
    let (sid, _) = node.client.session_open_fenced(60_000, job, 1).unwrap();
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
            other.session_open_fenced(60_000, job, 2)?;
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
    let mut node = start(&dir.0);
    let reopened = node
        .client
        .counter_get(y, false)
        .map_err(|e| e.status_code());
    assert!(entered);
    assert_eq!(reset, (high, 0));
    assert_eq!((revoked, live, reopened), (absent, absent, absent));
    if prefixed {
        assert_eq!(replies, [Ok(1), Ok(1), absent]);
    } else {
        assert_eq!(replies, [Ok(1), absent]);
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
    let mut node = start_timed(&dir.0);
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
    let mut node = start(&dir.0);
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
    let mut node = start(&dir.0);
    let b = node.counter;
    let job = JobId::new(0, 1);
    let (sid, _) = node.client.session_open_fenced(60_000, job, 1).unwrap();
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
        other.session_open_fenced(60_000, job, 2)?;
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
        assert_eq!(*streams.lock().unwrap(), [2, 3]);
    }
    let revoked = revoke.try_recv().unwrap().unwrap();
    let live = node
        .client
        .counter_get(a, false)
        .map_err(|e| e.status_code());
    let before = node.log.last_index();
    drop(node);
    let mut node = start(&dir.0);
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
    let mut node = start(&dir.0);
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
    let reopened = node.counter_after_restart(&dir.0);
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
    use rvisor_protocol::{Attempt, DATA_GRANT_OP_BIT1, DataGrant, DataGrantEntry, PlacementEpoch};

    let dir = fresh_dir("burst-grant");
    let clock = Arc::new(crate::ManualClock::new(1000));
    let mut node = start_with(&dir.0, DataServiceConfig::default(), clock.clone());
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
            .map(|id| DataGrantEntry::new(id, ObjectKind::Counter as u8, DATA_GRANT_OP_BIT1))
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
    let reopened = node.counter_after_restart(&dir.0);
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
    let mut node = start_timed(&dir.0);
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
