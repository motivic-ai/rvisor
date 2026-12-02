use super::*;

fn until(condition: impl Fn() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !condition() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

#[derive(Default)]
struct Pause {
    arrivals: AtomicUsize,
    release: AtomicBool,
}

impl Pause {
    fn arrive(&self) {
        self.arrivals.fetch_add(1, Ordering::Release);
        until(
            || self.release.load(Ordering::Acquire),
            Duration::from_secs(10),
        );
    }

    fn wait(&self, count: usize) {
        assert!(
            until(
                || self.arrivals.load(Ordering::Acquire) == count,
                Duration::from_secs(3)
            ),
            "burst did not reach its gate"
        );
    }

    fn resume(&self) {
        self.release.store(true, Ordering::Release);
    }
}

#[test]
fn admission_after_a_set_matches_the_reopened_wal() {
    let dir = fresh_dir("burst-set");
    let node = start(&dir.0);
    let pause = Arc::new(Pause::default());
    let parked = pause.clone();
    assert!(
        node.srv
            .service()
            .before_burst_gate
            .set(Box::new(move |_, _| parked.arrive()))
            .is_ok()
    );
    let mut setter = DataClient::connect(node.srv.bound_addr()).unwrap();
    setter
        .set_timeouts(Some(Duration::from_secs(3)), Some(Duration::from_secs(3)))
        .unwrap();
    let id = node.counter;
    let writer = std::thread::spawn(move || (node.pipelined_adds(&[1, 1]), node));
    pause.wait(1);
    assert_eq!(
        setter.counter_set(id, i64::MAX - 1, true).unwrap().1,
        i64::MAX - 1
    );
    pause.resume();
    assert!(until(|| writer.is_finished(), Duration::from_secs(3)));
    let (replies, mut node) = writer.join().unwrap();
    let live = node.counter();
    let replayed = node.counter_after_restart(&dir.0);
    assert_eq!(
        (replies, live, replayed),
        (
            vec![StatusCode::Ok, StatusCode::BoundViolated],
            i64::MAX,
            i64::MAX
        )
    );
}

fn burst_writer(svc: Arc<DataService>, ids: Vec<u64>) -> std::thread::JoinHandle<Vec<StatusCode>> {
    std::thread::spawn(move || {
        let mut frames = Vec::new();
        for (stream, oid) in (1..).zip(ids) {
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
    })
}

fn burst_with_waiting_deletes(opposing: bool) {
    let dir = fresh_dir("burst-delete");
    let mut node = start(&dir.0);
    let svc = node.srv.service().clone();
    let a = node.counter;
    let b = node
        .client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "sync", "b"))
        .unwrap()
        .object_id;
    let pause = Arc::new(Pause::default());
    let parked = pause.clone();
    assert!(
        svc.before_burst_gate
            .set(Box::new(move |id, pending| {
                if pending && (opposing || id == b) {
                    parked.arrive();
                }
            }))
            .is_ok()
    );

    let mut writers = vec![burst_writer(
        svc.clone(),
        if opposing { vec![a, b] } else { vec![a, b, a] },
    )];
    if opposing {
        writers.push(burst_writer(svc.clone(), vec![b, a]));
    }
    pause.wait(writers.len());
    let mut deletes = Vec::new();
    for id in [a, b].into_iter().take(writers.len()) {
        let mut client = DataClient::connect(node.srv.bound_addr()).unwrap();
        client
            .set_timeouts(Some(Duration::from_secs(8)), Some(Duration::from_secs(8)))
            .unwrap();
        let e = svc.lookup_object_unchecked(id).unwrap();
        deletes.push(std::thread::spawn(move || client.delete_object(id)));
        assert!(
            until(
                || e.pending_applies.inner.lock().unwrap().waiters > 0,
                Duration::from_secs(3)
            ),
            "delete did not wait on its entry's slot"
        );
    }
    pause.resume();
    // Local wait_empty times out after five seconds. Both requests must make progress
    // before that timeout, without an independent drainer.
    assert!(
        until(
            || writers.iter().all(|w| w.is_finished()) && deletes.iter().all(|d| d.is_finished()),
            Duration::from_secs(3)
        ),
        "burst and delete are waiting for the burst's own apply slot"
    );
    for writer in writers {
        let replies = writer.join().unwrap();
        assert_eq!(replies[0], StatusCode::Ok);
        assert_eq!(replies.last(), Some(&StatusCode::NotFound));
        if !opposing {
            assert_eq!(replies[1], StatusCode::Ok);
        }
    }
    for delete in deletes {
        assert!(delete.join().unwrap().unwrap());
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
    let writer = burst_writer(
        node.srv.service().clone(),
        vec![bounded, node.counter, bounded],
    );
    assert!(
        until(|| writer.is_finished(), Duration::from_secs(3)),
        "counter waited for its own preceding run"
    );
    assert_eq!(
        writer.join().unwrap(),
        [StatusCode::Ok, StatusCode::Ok, StatusCode::BoundViolated]
    );
}

#[test]
fn admission_waits_for_another_bursts_pending_add() {
    let dir = fresh_dir("burst-pending");
    let mut node = start(&dir.0);
    let svc = node.srv.service().clone();
    let a = node.counter;
    node.client.counter_set(a, i64::MAX - 1, true).unwrap();
    let b = node
        .client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "sync", "b"))
        .unwrap()
        .object_id;
    let entry = svc.lookup_object_unchecked(a).unwrap();
    let pause = Arc::new(Pause::default());
    let parked = pause.clone();
    assert!(
        svc.before_burst_gate
            .set(Box::new(move |id, _| {
                if id == b {
                    parked.arrive();
                }
            }))
            .is_ok()
    );
    let first = burst_writer(svc.clone(), vec![a, b]);
    pause.wait(1);
    let second = burst_writer(svc, vec![a, a]);
    let waited = until(
        || entry.pending_applies.inner.lock().unwrap().waiters > 0 || second.is_finished(),
        Duration::from_secs(3),
    ) && !second.is_finished();
    pause.resume();
    assert!(until(
        || first.is_finished() && second.is_finished(),
        Duration::from_secs(3)
    ));
    assert_eq!(first.join().unwrap(), [StatusCode::Ok; 2]);
    assert_eq!(second.join().unwrap(), [StatusCode::BoundViolated; 2]);
    assert!(waited, "second burst admitted against stale applied state");
    assert_eq!(
        node.log.last_index(),
        5,
        "only the first two adds reached the WAL"
    );
}

#[test]
fn retired_prepared_entry_cannot_write_to_its_replacement() {
    let dir = fresh_dir("burst-retired");
    let mut node = start(&dir.0);
    let svc = node.srv.service().clone();
    let pause = Arc::new(Pause::default());
    let parked = pause.clone();
    assert!(
        svc.before_burst_gate
            .set(Box::new(move |_, _| parked.arrive()))
            .is_ok()
    );
    let id = node.counter;
    let writer = burst_writer(svc, vec![id, id]);
    pause.wait(1);
    node.client
        .set_timeouts(Some(Duration::from_secs(3)), Some(Duration::from_secs(3)))
        .unwrap();
    assert!(node.client.delete_object(id).unwrap());
    let replacement = node
        .client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "sync", "c"))
        .unwrap()
        .object_id;
    assert_ne!(id, replacement);
    let before = node.log.last_index();
    pause.resume();
    assert!(until(|| writer.is_finished(), Duration::from_secs(3)));
    assert_eq!(writer.join().unwrap(), [StatusCode::NotFound; 2]);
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
fn failed_sync_only_answers_admitted_frames() {
    let dir = fresh_dir("burst-partial-sync");
    let mut node = start(&dir.0);
    node.client
        .counter_set(node.counter, i64::MAX - 1, true)
        .unwrap();
    node.log.fail_next_syncs(1);
    // The first sync fails. The poisoned log refuses the next enqueue immediately.
    for _ in 0..2 {
        assert_eq!(
            node.pipelined_adds(&[2, 1, 1]),
            [
                StatusCode::BoundViolated,
                StatusCode::InternalError,
                StatusCode::BoundViolated
            ]
        );
    }
    assert_eq!(node.counter(), i64::MAX - 1);
    assert_eq!(node.counter_after_restart(&dir.0), i64::MAX - 1);
}
