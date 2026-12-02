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
        svc.before_burst_gate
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
            svc.before_burst_gate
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
    svc.dispatch_durable_burst(1, Caller::None, &mut frames, &mut replies);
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
