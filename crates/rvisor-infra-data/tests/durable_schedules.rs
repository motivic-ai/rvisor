#![forbid(unsafe_code)]

//! Controlled service schedules. Publishing a committed entry and delivering its receipt
//! are separate events, just as they are on the Raft actor and request threads.
use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BinReader, BinWriter, CreateOrOpenReq, DataClient, DataError, DataLog, DataLogEntry,
    DataRaftStateMachine, DataServer, DataServerHandle, DataService, DataServiceConfig,
    FLAG_STALE_OK, ListenEndpoint, ManualClock, ObjectKind, Opcode,
};
use rvisor_protocol::LeaderTerm;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

fn client(server: &DataServerHandle) -> DataClient {
    let c = DataClient::connect_str(&server.bound_addr().to_string()).unwrap();
    let timeout = Some(Duration::from_secs(8));
    c.set_timeouts(timeout, timeout).unwrap();
    c
}

fn release_soon(log: &Arc<ScheduledLog>) -> thread::JoinHandle<()> {
    let log = log.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        log.release.store(true, Ordering::Release);
    })
}
#[derive(Copy, Clone, Default, PartialEq)]
enum Action {
    #[default]
    Commit,
    HoldReceipt,
    HoldSecondReceipt,
    HoldCommit,
    RefuseAndHoldReceipt,
    HoldAfterCommit,
    TimeoutAfterAppend,
    RefuseBeforeAppend,
    HoldIndexUpdate,
    HoldBeforeAppend,
    PanicBeforeAppend,
}

#[derive(Default)]
struct ScheduledLog {
    stop_barrier: AtomicBool,
    hold_receipt_unresolved: AtomicBool,
    refuse_on_barrier: AtomicBool,
    ack_refused: AtomicBool,
    snapshot: AtomicBool,
    hold_snapshot: AtomicBool,
    snapshot_taken: AtomicBool,
    release_snapshot: AtomicBool,
    hold_serial: AtomicBool,
    follower_path: AtomicBool,
    resume_follower: AtomicBool,
    records: Mutex<Vec<DataLogEntry>>,
    term: AtomicU64,
    next_action: Mutex<Action>,
    generation: AtomicU64,
    refused_tokens: AtomicU64,
    hold_token: AtomicU64,
    second_hold_token: AtomicU64,
    second_entered: AtomicBool,
    release_second: AtomicBool,
    uncommitted: Mutex<Option<Vec<u8>>>,
    index_token: AtomicU64,
    entered: AtomicBool,
    release: AtomicBool,
    subsequent_submit: AtomicBool,
    fail_serial: AtomicBool,
    clock_ms: AtomicU64,
    hold_dependent: AtomicBool,
    dependent_entered: AtomicBool,
    release_dependent: AtomicBool,
}

fn join<T>(handle: thread::JoinHandle<T>) -> T {
    let until = Instant::now() + Duration::from_secs(10);
    while !handle.is_finished() {
        assert!(Instant::now() < until, "scheduled thread did not finish");
        thread::sleep(Duration::from_millis(1));
    }
    handle.join().unwrap()
}

fn wait_for(flag: &AtomicBool) {
    let until = Instant::now() + Duration::from_secs(8);
    while !flag.load(Ordering::Acquire) {
        assert!(Instant::now() < until, "schedule rendezvous timed out");
        thread::sleep(Duration::from_millis(1));
    }
}

/// Parks a call into the log. It gives up quietly: a panic in a request's thread would
/// strand its apply slot, and the test would hang instead of failing its own assertion.
fn hold(flag: &AtomicBool) {
    let until = Instant::now() + Duration::from_secs(8);
    while !flag.load(Ordering::Acquire) && Instant::now() < until {
        thread::sleep(Duration::from_millis(1));
    }
}

// A receipt belongs to its writer. Park that thread when it goes to publish the index.
thread_local! {
    static HOLD_INDEX: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl rvisor_infra_data::Clock for ScheduledLog {
    fn now_ms(&self) -> u64 {
        if thread::current().name() == Some("old-standalone-tick") {
            self.snapshot_taken.store(true, Ordering::Release);
            hold(&self.release_snapshot);
        }

        if matches!(
            thread::current().name(),
            Some("prepared-dict-put" | "prepared-create" | "prepared-tick")
        ) {
            self.entered.store(true, Ordering::Release);
            hold(&self.release);
        }
        1000 + self.clock_ms.load(Ordering::Acquire)
    }
}

impl ScheduledLog {
    fn park_serial(&self) {
        if self.hold_serial.swap(false, Ordering::AcqRel) {
            self.entered.store(true, Ordering::Release);
            hold(&self.release);
        }
    }
}

impl DataLog for ScheduledLog {
    fn append(&self, p: &[u8]) -> Result<u64, DataError> {
        self.park_serial();
        let mut v = self.records.lock().unwrap();
        let index = v.len() as u64 + 1;
        v.push(DataLogEntry {
            index,
            term: self.leader_term(),
            payload: p.to_vec(),
        });
        Ok(index)
    }
    fn append_for_term(&self, payload: &[u8], term: LeaderTerm) -> Result<u64, DataError> {
        self.park_serial();
        if term != self.leader_term() || self.fail_serial.swap(false, Ordering::AcqRel) {
            return Err(DataError::NotLeader {
                leader_addr: String::new(),
                msg: "stale term".into(),
            });
        }
        self.append(payload)
    }
    fn append_batch(&self, p: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        p.iter().map(|b| self.append(b)).collect()
    }
    fn refusal_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
    fn append_enqueue_for_term(
        &self,
        p: &[u8],
        term: Option<LeaderTerm>,
        dependency: Option<u64>,
    ) -> Result<(u64, u64), DataError> {
        self.park_serial();
        let mode = std::mem::take(&mut *self.next_action.lock().unwrap());
        assert!(
            mode != Action::PanicBeforeAppend,
            "writer unwound before append"
        );
        if mode == Action::HoldBeforeAppend {
            self.entered.store(true, Ordering::Release);
            hold(&self.release);
        }
        if mode == Action::RefuseBeforeAppend {
            self.stop_barrier.store(true, Ordering::Release);
            return Err(DataError::InvalidArgument("refused before append".into()));
        }
        let own_refusal =
            mode == Action::RefuseAndHoldReceipt || term.is_some_and(|t| t != self.leader_term());
        let refused = own_refusal || dependency.is_some_and(|g| g != self.refusal_generation());
        let token = if mode == Action::HoldCommit {
            assert!(!refused);
            *self.uncommitted.lock().unwrap() = Some(p.to_vec());
            i64::MAX as u64
        } else if refused {
            // As the actor: a refusal for a dependency is not counted.
            if own_refusal {
                self.generation.fetch_add(1, Ordering::AcqRel);
            }
            u64::MAX - self.refused_tokens.fetch_add(1, Ordering::AcqRel)
        } else {
            self.append(p)?
        };
        if mode == Action::HoldReceipt || mode == Action::RefuseAndHoldReceipt {
            self.hold_token.store(token, Ordering::Release);
        }
        if mode == Action::TimeoutAfterAppend {
            self.stop_barrier.store(true, Ordering::Release);
            return Err(DataError::Timeout("enqueue lost its receipt".into()));
        }
        if mode == Action::HoldSecondReceipt {
            self.second_hold_token.store(token, Ordering::Release);
        }
        if mode == Action::HoldIndexUpdate {
            self.index_token.store(token, Ordering::Release);
        }
        if mode == Action::HoldAfterCommit {
            self.entered.store(true, Ordering::Release);
            hold(&self.release);
        }
        if mode == Action::Commit && self.entered.load(Ordering::Acquire) {
            self.subsequent_submit.store(true, Ordering::Release);
        }
        Ok((0, token))
    }
    fn proposal_timeout(&self) -> Duration {
        if self.hold_receipt_unresolved.load(Ordering::Acquire) {
            Duration::from_millis(100)
        } else {
            Duration::from_secs(5)
        }
    }
    fn is_unresolved(&self, token: u64) -> bool {
        self.hold_receipt_unresolved.load(Ordering::Acquire)
            && token == i64::MAX as u64
            && self.uncommitted.lock().unwrap().is_some()
    }
    fn poll_unresolved(&self, token: u64) -> rvisor_infra_data::UnresolvedSync {
        use rvisor_infra_data::UnresolvedSync::*;
        assert_eq!(token, i64::MAX as u64);
        if self.ack_refused.load(Ordering::Acquire) {
            self.uncommitted.lock().unwrap().take();
            Lost
        } else {
            Pending
        }
    }
    fn wait_synced_index(&self, token: u64) -> Result<u64, DataError> {
        if self.is_unresolved(token) {
            return Err(DataError::Timeout("actor has not answered".into()));
        }
        if token == i64::MAX as u64 {
            self.entered.store(true, Ordering::Release);
            hold(&self.release);
            let payload = self.uncommitted.lock().unwrap().take().unwrap();
            return self.append(&payload);
        }
        if token == self.hold_token.load(Ordering::Acquire) {
            self.entered.store(true, Ordering::Release);
            hold(&self.release);
        }
        if token == self.second_hold_token.load(Ordering::Acquire) {
            self.second_entered.store(true, Ordering::Release);
            hold(&self.release_second);
        }
        if token > i64::MAX as u64 {
            if token != self.hold_token.load(Ordering::Acquire)
                && self.hold_dependent.swap(false, Ordering::AcqRel)
            {
                self.dependent_entered.store(true, Ordering::Release);
                hold(&self.release_dependent);
            }
            return Err(DataError::NotLeader {
                leader_addr: String::new(),
                msg: "refused before append".into(),
            });
        }
        HOLD_INDEX.set(self.index_token.load(Ordering::Acquire) == token);
        Ok(token)
    }
    fn replay_from(&self, i: u64) -> Result<Vec<DataLogEntry>, DataError> {
        Ok(self
            .records
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.index >= i)
            .cloned()
            .collect())
    }
    fn last_index(&self) -> u64 {
        self.records.lock().unwrap().len() as u64
    }
    fn leader_term(&self) -> LeaderTerm {
        LeaderTerm(self.term.load(Ordering::Acquire))
    }
    fn advance_leader_term(&self, t: LeaderTerm) -> Result<LeaderTerm, DataError> {
        self.term.fetch_max(t.0, Ordering::AcqRel);
        Ok(self.leader_term())
    }
    fn is_replicated(&self) -> bool {
        // On a thread of this name, the fifth call of a durable one-call `QueueGet` is the one
        // in `enqueue_pipelined_under_gate`: after the messages are selected, before the slot.
        thread_local! { static CALLS: std::cell::Cell<u8> = const { std::cell::Cell::new(0) }; }
        if thread::current().name() == Some("after-selection") {
            let n = CALLS.get() + 1;
            CALLS.set(n);
            if n == 5 {
                self.snapshot_taken.store(true, Ordering::Release);
                hold(&self.release_snapshot);
            }
        }
        if HOLD_INDEX.replace(false) {
            self.entered.store(true, Ordering::Release);
            hold(&self.release);
        }
        true
    }
    fn is_leader(&self) -> bool {
        if thread::current().name() == Some("delayed-follower")
            && !self.follower_path.load(Ordering::Acquire)
        {
            self.follower_path.store(true, Ordering::Release);
            hold(&self.resume_follower);
            return false;
        }
        true
    }
    fn has_state_snapshot(&self) -> bool {
        self.snapshot.load(Ordering::Acquire)
    }
    fn linearize_barrier(&self) -> Result<u64, DataError> {
        if self.stop_barrier.load(Ordering::Acquire)
            || thread::current().name() == Some("discard-during-submit")
        {
            return Err(DataError::Draining("Raft stopped after commit".into()));
        }
        if self.refuse_on_barrier.swap(false, Ordering::AcqRel) {
            self.generation.fetch_add(1, Ordering::AcqRel);
            self.ack_refused.store(true, Ordering::Release);
        }
        if thread::current().name() == Some("prepared-read") {
            self.entered.store(true, Ordering::Release);
            hold(&self.release);
        }
        Ok(self.last_index())
    }
    fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, DataError> {
        if !self.has_state_snapshot() {
            return Ok(None);
        }
        use rvisor_infra_log::raft::StateMachine;
        let mut sm = DataRaftStateMachine::default();
        for e in self.replay_from(0)? {
            assert!(sm.apply(e.index, e.term, &e.payload).is_empty());
        }
        if self.hold_snapshot.swap(false, Ordering::AcqRel) {
            self.snapshot_taken.store(true, Ordering::Release);
            hold(&self.release_snapshot);
        }
        Ok(Some((
            sm.last_applied_index(),
            sm.encode_snapshot().unwrap(),
        )))
    }
    fn compact_up_to(&self, _: u64) -> Result<(), DataError> {
        Ok(())
    }
    fn flush(&self) -> Result<(), DataError> {
        Ok(())
    }
}

fn setup(kind: ObjectKind) -> (Arc<ScheduledLog>, DataServerHandle, DataClient, u64) {
    setup_catalog(kind, false)
}

fn setup_catalog(
    kind: ObjectKind,
    snapshots: bool,
) -> (Arc<ScheduledLog>, DataServerHandle, DataClient, u64) {
    setup_server(kind, snapshots, true)
}

fn setup_server(
    kind: ObjectKind,
    snapshots: bool,
    reaper: bool,
) -> (Arc<ScheduledLog>, DataServerHandle, DataClient, u64) {
    let log = Arc::new(ScheduledLog::default());
    log.term.store(1, Ordering::Release);
    log.snapshot.store(snapshots, Ordering::Release);
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                time_durable_writes: true,
                ..Default::default()
            },
            log.clone(),
            Arc::new(MemoryStore::new()),
            log.clone(),
        )
        .unwrap(),
    );
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .unwrap()
        .with_reaper(reaper)
        .spawn();
    let mut c = client(&server);
    let oid = c
        .create_or_open(&CreateOrOpenReq::named(kind, "test", "obj"))
        .unwrap()
        .object_id;
    (log, server, c, oid)
}

#[test]
fn refused_get_preserves_fifo() {
    let (log, server, mut first, q) = setup(ObjectKind::Queue);
    first
        .queue_put_batch(q, &["first", "second"], true)
        .unwrap();
    let mut later = client(&server);
    *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
    let a = thread::spawn(move || first.queue_get(q, "a", 1, 0, 60000, true));
    wait_for(&log.entered);
    let b = thread::spawn(move || later.queue_get(q, "b", 1, 0, 60000, true));
    wait_for(&log.subsequent_submit);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(a), Err(DataError::NotLeader { .. })));
    let second = join(b);
    assert!(
        matches!(second, Err(DataError::NotLeader { .. })),
        "dependent get: {second:?}"
    );
    let mut c = client(&server);
    let item = c.queue_get(q, "c", 1, 0, 60000, true).unwrap().remove(0);
    let next = c.queue_get(q, "c", 1, 0, 60000, true).unwrap().remove(0);
    server.shutdown();
    assert_eq!(
        (item.seq, next.seq),
        (0, 1),
        "FIFO after a definite refusal"
    );
}

#[test]
fn a_refusal_stops_at_the_writes_in_flight() {
    let (log, server, mut first, q) = setup(ObjectKind::Queue);
    first
        .queue_put_batch(q, &["first", "second"], true)
        .unwrap();
    let mut second = client(&server);
    let mut third = client(&server);
    log.hold_dependent.store(true, Ordering::Release);
    *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
    let a = thread::spawn(move || first.queue_get(q, "a", 1, 0, 60000, true));
    wait_for(&log.entered);
    let b = thread::spawn(move || second.queue_get(q, "b", 1, 0, 60000, true));
    wait_for(&log.dependent_entered);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(a), Err(DataError::NotLeader { .. })));
    // The dependent get is still in the queue when this one arrives.
    let c = thread::spawn(move || third.queue_get(q, "c", 1, 0, 60000, true));
    thread::sleep(Duration::from_millis(200));
    log.release_dependent.store(true, Ordering::Release);
    assert!(matches!(join(b), Err(DataError::NotLeader { .. })));
    let item = join(c).expect("a get that arrived after the refusal");
    server.shutdown();
    assert_eq!(item[0].seq, 0, "FIFO after the refused gets drained");
}

#[test]
fn takeover_applies_committed_add_once() {
    let (log, server, mut writer, oid) = setup(ObjectKind::Counter);
    let mut reader = client(&server);
    *log.next_action.lock().unwrap() = Action::HoldReceipt;
    let a = thread::spawn(move || writer.counter_add(oid, 1, true));
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    // A stale-allowed read on a leader still synchronizes its term.
    let timer = release_soon(&log);
    assert_eq!(reader.counter_get(oid, true).unwrap(), 1);
    join(timer);
    let reply = join(a).unwrap();
    let value = reader.counter_get(oid, false).unwrap();
    server.shutdown();
    assert_eq!((reply, value), (1, 1), "one committed add across takeover");
}

#[test]
fn scan_counts_committed_put() {
    let (log, server, mut writer, q) = setup(ObjectKind::Queue);
    let mut reader = client(&server);
    let before = log.last_index();
    *log.next_action.lock().unwrap() = Action::HoldReceipt;
    let a = thread::spawn(move || writer.queue_put_batch(q, &["first"], true));
    wait_for(&log.entered);
    assert_eq!(log.replay_from(before + 1).unwrap().len(), 1);
    let timer = release_soon(&log);
    let count = reader
        .object_scan("test", None, "", None, 10)
        .unwrap()
        .entries[0]
        .count;
    join(timer);
    join(a).unwrap();
    server.shutdown();
    assert_eq!(count, 1, "count after a ReadIndex covering the put");
}

#[test]
fn read_sees_commit_before_submit_returns() {
    let (log, server, mut writer, oid) = setup(ObjectKind::Counter);
    let mut reader = client(&server);
    let before = log.last_index();
    *log.next_action.lock().unwrap() = Action::HoldAfterCommit;
    let a = thread::spawn(move || writer.counter_add(oid, 1, true));
    wait_for(&log.entered);
    assert_eq!(log.replay_from(before + 1).unwrap().len(), 1);
    let timer = release_soon(&log);
    let value = reader.counter_get(oid, false).unwrap();
    join(timer);
    join(a).unwrap();
    server.shutdown();
    assert_eq!(
        value, 1,
        "leader read after commit but before submit returned"
    );
}

#[test]
fn delayed_follower_read_preserves_leader_catalog() {
    let log = Arc::new(ScheduledLog::default());
    log.term.store(1, Ordering::Release);
    log.snapshot.store(true, Ordering::Release);
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            log.clone(),
            Arc::new(MemoryStore::new()),
            Arc::new(ManualClock::new(1000)),
        )
        .unwrap(),
    );
    let oid = svc
        .create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "test", "c"))
        .unwrap()
        .object_id;
    fn get(svc: &DataService, oid: u64, flags: u16) -> i64 {
        let mut out = BinWriter::new();
        svc.dispatch_frame(
            Opcode::CounterGet,
            flags,
            1,
            oid.to_le_bytes().to_vec(),
            &mut out,
        )
        .0
        .unwrap();
        BinReader::new(out.as_slice()).read_i64().unwrap()
    }
    log.term.store(2, Ordering::Release);
    let replica = svc.clone();
    let follower = thread::Builder::new()
        .name("delayed-follower".into())
        .spawn(move || get(&replica, oid, FLAG_STALE_OK))
        .unwrap();
    wait_for(&log.follower_path);
    log.term.store(3, Ordering::Release);
    assert_eq!(get(&svc, oid, 0), 0);
    *log.next_action.lock().unwrap() = Action::HoldBeforeAppend;
    let replica = svc.clone();
    let writer = thread::spawn(move || {
        let mut payload = BinWriter::new();
        payload.write_u64(oid);
        payload.write_i64(1);
        let mut out = BinWriter::new();
        replica
            .dispatch_frame(Opcode::CounterAdd, 0, 2, payload.into_vec(), &mut out)
            .0
            .unwrap();
        BinReader::new(out.as_slice()).read_i64().unwrap()
    });
    wait_for(&log.entered);
    log.resume_follower.store(true, Ordering::Release);
    let timer = release_soon(&log);
    assert_eq!(join(follower), 0);
    assert_eq!(get(&svc, oid, FLAG_STALE_OK), 0);
    log.release.store(true, Ordering::Release);
    let ack = join(writer);
    join(timer);
    let seen = get(&svc, oid, 0);
    assert_eq!(
        (ack, seen),
        (1, 1),
        "later linearizable read on the same term-3 leader"
    );
}

#[test]
fn refused_ack_preserves_entire_dependent_batch() {
    let (log, server, mut first, q) = setup(ObjectKind::Queue);
    first
        .queue_put_batch(q, &["first", "second"], true)
        .unwrap();
    let items = first.queue_get(q, "consumer", 2, 0, 60000, false).unwrap();
    let ids = [items[0].delivery_id, items[1].delivery_id];
    let mut later = client(&server);
    *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
    let a = thread::spawn(move || first.queue_ack(q, &ids[..1], true));
    wait_for(&log.entered);
    let b = thread::spawn(move || later.queue_ack(q, &ids, true));
    wait_for(&log.subsequent_submit);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(a), Err(DataError::NotLeader { .. })));
    let second = join(b);
    assert!(
        matches!(second, Err(DataError::NotLeader { .. })),
        "dependent ack: {second:?}"
    );
    assert_eq!(client(&server).queue_ack(q, &ids, true).unwrap(), 2);
    server.shutdown();
}

#[test]
fn prepared_queue_put_cannot_enter_a_new_term() {
    let (log, server, mut writer, q) = setup(ObjectKind::Queue);
    let before = log.last_index();
    *log.next_action.lock().unwrap() = Action::HoldBeforeAppend;
    let put = thread::spawn(move || writer.queue_put_batch(q, &["old"], true));
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put), Err(DataError::NotLeader { .. })));
    assert_eq!(log.last_index(), before);
    client(&server).queue_put_batch(q, &["new"], true).unwrap();
}

#[test]
fn counter_delta_follows_pending_add() {
    let (log, server, mut writer, oid) = setup(ObjectKind::Counter);
    *log.next_action.lock().unwrap() = Action::HoldReceipt;
    let add = thread::spawn(move || writer.counter_add(oid, 1, true));
    wait_for(&log.entered);
    let before = log.last_index();
    let timer = release_soon(&log);
    let merged = client(&server)
        .sync_counter_delta(
            "test",
            "obj",
            2,
            &[rvisor_infra_data::CounterDeltaSlot {
                region_id: 2,
                pos: 7,
                neg: 0,
            }],
        )
        .unwrap();
    assert_eq!(merged, 8);
    assert_eq!(join(add).unwrap(), 1);
    assert_eq!(log.last_index(), before + 1);
    join(timer);
}

#[test]
fn dict_delta_follows_pending_put() {
    let (log, server, mut writer, oid) = setup(ObjectKind::Dict);
    *log.next_action.lock().unwrap() = Action::HoldReceipt;
    let put = thread::spawn(move || writer.dict_put(oid, &[("key", "local")], true));
    wait_for(&log.entered);
    let timer = release_soon(&log);
    // The remote version predates the put, so it must lose the merge.
    let merged = client(&server)
        .sync_dict_delta(
            "test",
            "obj",
            2,
            &[rvisor_infra_data::DictDeltaEntry {
                key: b"key".to_vec(),
                deleted: false,
                hlc_ms: 1,
                logical: 0,
                region_id: 2,
                value: b"remote".to_vec(),
            }],
        )
        .unwrap();
    assert_eq!(merged, 0);
    join(put).unwrap();
    join(timer);
}

#[test]
fn takeover_sees_index_when_apply_slot_disappears() {
    let (log, server, mut writer, oid) = setup(ObjectKind::Counter);
    *log.next_action.lock().unwrap() = Action::HoldIndexUpdate;
    let add = thread::spawn(move || writer.counter_add(oid, 1, true));
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    let timer = release_soon(&log);
    let value = client(&server).counter_get(oid, true).unwrap();
    assert_eq!(join(add).unwrap(), 1);
    join(timer);
    assert_eq!(
        value, 1,
        "takeover replayed a record already owned by a waiter"
    );
}

fn recover(server: &DataServerHandle) -> u64 {
    let svc = server.service().clone();
    join(thread::spawn(move || svc.recover_leadership())).unwrap()
}

fn prepared_dict_put(
    server: &DataServerHandle,
    oid: u64,
) -> thread::JoinHandle<Result<(), DataError>> {
    let svc = server.service().clone();
    thread::Builder::new()
        .name("prepared-dict-put".into())
        .spawn(move || {
            let mut req = BinWriter::new();
            req.write_u64(oid);
            req.write_u32(1);
            req.write_bytes(b"k");
            req.write_bytes(b"v");
            svc.dispatch_frame(Opcode::DictPut, 0, 1, req.into_vec(), &mut BinWriter::new())
                .0
        })
        .unwrap()
}

#[test]
fn deleted_entry_refuses_a_prepared_write() {
    let (log, server, mut c, oid) = setup(ObjectKind::Dict);
    let put = prepared_dict_put(&server, oid);
    wait_for(&log.entered);
    assert!(c.delete_object(oid).unwrap());
    let end = log.last_index();
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put), Err(DataError::NotFound(_))));
    assert_eq!(log.last_index(), end);
}

#[test]
fn same_term_resync_refuses_a_prepared_write() {
    let (log, server, _, oid) = setup_catalog(ObjectKind::Dict, true);
    let put = prepared_dict_put(&server, oid);
    wait_for(&log.entered);
    let end = recover(&server);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put),Err(DataError::NotLeader{msg,..}) if msg.contains("resync")));
    assert_eq!(log.last_index(), end);
}

#[test]
fn recovering_catalog_fences_creation_after_its_walk() {
    let (log, server, _, _) = setup_catalog(ObjectKind::Dict, true);
    let svc = server.service().clone();
    let create = thread::Builder::new()
        .name("prepared-create".into())
        .spawn(move || {
            svc.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Dict, "test", "new"))
        })
        .unwrap();
    wait_for(&log.entered);
    log.hold_snapshot.store(true, Ordering::Release);
    let svc = server.service().clone();
    let recovery = thread::spawn(move || svc.recover_leadership());
    wait_for(&log.snapshot_taken);
    log.release.store(true, Ordering::Release);
    let timer_log = log.clone();
    let timer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        timer_log.release_snapshot.store(true, Ordering::Release);
    });
    assert!(matches!(join(create), Err(DataError::NotLeader { .. })));
    join(timer);
    join(recovery).unwrap();
}

#[test]
fn serial_set_cannot_enter_a_new_term() {
    let (log, server, mut writer, oid) = setup(ObjectKind::Counter);
    log.hold_serial.store(true, Ordering::Release);
    let before = log.last_index();
    let set = thread::spawn(move || writer.counter_set(oid, 7, true));
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(set), Err(DataError::NotLeader { .. })));
    assert_eq!(log.last_index(), before);
    assert_eq!(client(&server).counter_get(oid, false).unwrap(), 0);
}

#[test]
fn forced_snapshot_includes_pending_same_term_commit() {
    let (log, server, mut writer, oid) = setup_catalog(ObjectKind::Counter, true);
    let before = log.last_index();
    *log.next_action.lock().unwrap() = Action::HoldCommit;
    let add = thread::spawn(move || writer.counter_add(oid, 1, true));
    wait_for(&log.entered);
    assert_eq!(log.last_index(), before);
    let timer = release_soon(&log);
    let restored = recover(&server);
    assert_eq!(join(add).unwrap(), 1);
    join(timer);
    assert_eq!(client(&server).counter_get(oid, false).unwrap(), 1);
    assert_eq!(restored, before + 1);
}

#[test]
fn parked_write_pre_submit_unwind_releases_the_reservation() {
    let (log, server, mut client, id) = setup(ObjectKind::Counter);
    *log.next_action.lock().unwrap() = Action::PanicBeforeAppend;
    let mut request = BinWriter::new();
    request.write_u64(id);
    request.write_i64(1);
    let mut out = BinWriter::new();
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        server
            .service()
            .dispatch_frame(Opcode::CounterAdd, 0, 1, request.into_vec(), &mut out)
    }));
    assert!(panic.is_err());
    assert_eq!(client.counter_set(id, 7, true).unwrap(), (0, 7));
}

#[test]
fn a_write_without_a_predecessor_is_not_refused_for_another_objects_refusal() {
    let (log, server, mut y, counter_y) = setup(ObjectKind::Counter);
    let mut x = client(&server);
    let counter_x = x
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "test",
            "other",
        ))
        .unwrap()
        .object_id;
    // Y has read the refusal count and is about to submit.
    *log.next_action.lock().unwrap() = Action::HoldBeforeAppend;
    let add_y = thread::spawn(move || y.counter_add(counter_y, 1, true));
    wait_for(&log.entered);
    // X is refused meanwhile.
    let refused_before = log.refusal_generation();
    *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
    let add_x = thread::spawn(move || x.counter_add(counter_x, 1, true));
    let until = Instant::now() + Duration::from_secs(8);
    while log.refusal_generation() == refused_before {
        assert!(Instant::now() < until, "the refusal never reached the log");
        thread::sleep(Duration::from_millis(1));
    }
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(add_x), Err(DataError::NotLeader { .. })));
    assert_eq!(join(add_y).expect("a write with nothing ahead of it"), 1);
    server.shutdown();
}

#[test]
fn a_tick_admitted_in_one_term_closes_no_session_in_the_next() {
    // No reaper thread: the only tick is the one this test parks.
    let (log, server, mut c, _) = setup_server(ObjectKind::Counter, false, false);
    let (session, _) = c.open_session(10, "s").unwrap();
    log.clock_ms.store(100, Ordering::Release);
    let end = log.last_index();
    let svc = server.service().clone();
    let tick = thread::Builder::new()
        .name("prepared-tick".into())
        .spawn(move || svc.tick_reaper())
        .unwrap();
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    join(tick);
    assert_eq!(
        log.last_index(),
        end,
        "a close was logged in a term the tick did not see"
    );
    // Back before the expiry, so that the heartbeat is refused only if the session is gone.
    log.clock_ms.store(0, Ordering::Release);
    c.heartbeat_session(session, 60_000)
        .expect("the session is still open");
    server.shutdown();
}

#[test]
fn a_failed_create_takes_no_acknowledged_write_with_it() {
    let (log, server, _, _) = setup(ObjectKind::Dict);
    log.hold_serial.store(true, Ordering::Release);
    let mut creator = client(&server);
    let create = thread::spawn(move || {
        creator.create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "test", "new"))
    });
    wait_for(&log.entered);
    // The entry is in the catalog and its CREATE is in flight. A second create-or-open finds
    // it and queues at its gate.
    let mut writer = client(&server);
    let opening = thread::spawn(move || {
        let res = writer.create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "test", "new"));
        (res, writer)
    });
    thread::sleep(Duration::from_millis(200));
    log.fail_serial.store(true, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(create), Err(DataError::NotLeader { .. })));
    let (res, mut writer) = join(opening);
    match res {
        // It logged the object itself: the object exists and takes a write.
        Ok(opened) => {
            writer
                .dict_put(opened.object_id, &[("k", "v")], true)
                .unwrap();
            assert_eq!(writer.dict_len(opened.object_id, false).unwrap(), 1);
        }
        // The creation was rolled back first: no id was handed out.
        Err(err) => assert!(matches!(err, DataError::NotLeader { .. }), "{err:?}"),
    }
    server.shutdown();
}

#[test]
fn a_get_that_selected_past_a_refused_one_is_refused_though_it_drained_first() {
    let (log, server, mut first, q) = setup(ObjectKind::Queue);
    first
        .queue_put_batch(q, &["first", "second"], true)
        .unwrap();
    *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
    let a = thread::spawn(move || first.queue_get(q, "a", 1, 0, 60000, true));
    wait_for(&log.entered);
    let svc = server.service().clone();
    let b = thread::Builder::new()
        .name("after-selection".into())
        .spawn(move || {
            let mut req = BinWriter::new();
            req.write_u64(q);
            req.write_str("b");
            req.write_u32(1);
            req.write_u32(0);
            req.write_u64(60000);
            req.write_u8(1);
            svc.dispatch_frame(
                Opcode::QueueGet,
                rvisor_infra_data::FLAG_DURABLE,
                1,
                req.into_vec(),
                &mut BinWriter::new(),
            )
            .0
        })
        .unwrap();
    // B has selected the second message and has no slot yet. The refused get drains.
    wait_for(&log.snapshot_taken);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(a), Err(DataError::NotLeader { .. })));
    log.release_snapshot.store(true, Ordering::Release);
    let second = join(b);
    server.shutdown();
    assert!(
        matches!(second, Err(DataError::NotLeader { .. })),
        "second get: {second:?}"
    );
}

#[test]
fn a_put_prepared_before_a_takeover_does_not_enter_the_new_term() {
    let (log, server, _, oid) = setup(ObjectKind::Dict);
    let pending = prepared_dict_put(&server, oid);
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    let end = recover(&server);
    log.release.store(true, Ordering::Release);
    let result = join(pending);
    server.shutdown();
    assert!(
        matches!(result, Err(DataError::NotLeader { .. })),
        "{result:?}"
    );
    assert_eq!(log.last_index(), end);
}

#[test]
fn a_create_called_without_dispatch_is_pinned_to_its_term() {
    let (log, server, _, _) = setup_catalog(ObjectKind::Dict, true);
    let svc = server.service().clone();
    let end = log.last_index();
    log.hold_serial.store(true, Ordering::Release);
    let create = thread::spawn(move || {
        svc.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Dict, "test", "term-one"))
    });
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    let result = join(create);
    server.shutdown();
    assert!(
        matches!(result, Err(DataError::NotLeader { .. })),
        "{result:?}"
    );
    assert_eq!(log.last_index(), end);
}

#[test]
fn an_empty_counter_delta_returns_a_value_not_behind_a_committed_add() {
    let (log, server, mut c, oid) = setup_catalog(ObjectKind::Counter, true);
    *log.next_action.lock().unwrap() = Action::HoldReceipt;
    let add = thread::spawn(move || c.counter_add(oid, 1, true));
    wait_for(&log.entered);
    let timer = release_soon(&log);
    let value = client(&server)
        .sync_counter_delta("test", "obj", 2, &[])
        .unwrap();
    join(timer);
    join(add).unwrap();
    server.shutdown();
    assert_eq!(value, 1);
}

#[test]
fn an_explicit_sync_on_a_leader_returns_an_index_its_objects_have_reached() {
    let (log, server, mut first, oid) = setup(ObjectKind::Counter);
    let mut second = client(&server);
    *log.next_action.lock().unwrap() = Action::HoldReceipt;
    let a = thread::spawn(move || first.counter_add(oid, 1, true));
    wait_for(&log.entered);
    // The second add's receipt publishes its index while its apply waits behind the first.
    let b = thread::spawn(move || second.counter_add(oid, 1, true));
    let until = Instant::now() + Duration::from_secs(8);
    while !log.subsequent_submit.load(Ordering::Acquire) {
        assert!(Instant::now() < until, "the second add was never submitted");
        thread::sleep(Duration::from_millis(1));
    }
    let timer = release_soon(&log);
    let svc = server.service().clone();
    let index = svc.sync_from_log().unwrap();
    let mut out = BinWriter::new();
    svc.dispatch_frame(
        Opcode::CounterGet,
        FLAG_STALE_OK,
        1,
        oid.to_le_bytes().to_vec(),
        &mut out,
    )
    .0
    .unwrap();
    let value = BinReader::new(out.as_slice()).read_i64().unwrap();
    join(timer);
    join(a).unwrap();
    join(b).unwrap();
    server.shutdown();
    assert_eq!((index, value), (log.last_index(), 2));
}

#[test]
fn a_read_whose_barrier_lands_in_a_later_term_is_refused() {
    let (log, server, _, oid) = setup(ObjectKind::Counter);
    let svc = server.service().clone();
    let read = thread::Builder::new()
        .name("prepared-read".into())
        .spawn(move || {
            let mut out = BinWriter::new();
            svc.dispatch_frame(
                Opcode::CounterGet,
                0,
                1,
                oid.to_le_bytes().to_vec(),
                &mut out,
            )
            .0
        })
        .unwrap();
    // The read took the catalog as synchronized in term 1 and is at its barrier.
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(read), Err(DataError::NotLeader { .. })));
    server.shutdown();
}

/// The same read of an object the term-1 catalog does not have: "not found" would be an answer
/// from the old catalog just as a value is.
#[test]
fn a_read_whose_barrier_lands_in_a_later_term_does_not_report_an_object_missing() {
    let (log, server, _, oid) = setup(ObjectKind::Counter);
    let svc = server.service().clone();
    let read = thread::Builder::new()
        .name("prepared-read".into())
        .spawn(move || {
            let mut out = BinWriter::new();
            svc.dispatch_frame(
                Opcode::CounterGet,
                0,
                1,
                (oid + 1).to_le_bytes().to_vec(),
                &mut out,
            )
            .0
        })
        .unwrap();
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(read), Err(DataError::NotLeader { .. })));
    server.shutdown();
}

/// A mutation answered without a proposal is an answer from the catalog too: a compare-and-set
/// that found another value must not report it from the term-1 catalog once the barrier
/// succeeded in term 2.
#[test]
fn a_cas_mismatch_whose_barrier_lands_in_a_later_term_is_refused() {
    let (log, server, _, oid) = setup(ObjectKind::Counter);
    let svc = server.service().clone();
    let cas = thread::Builder::new()
        .name("prepared-read".into())
        .spawn(move || {
            let mut req = BinWriter::new();
            req.write_u64(oid);
            req.write_i64(9);
            req.write_i64(50);
            svc.dispatch_frame(
                Opcode::CounterCas,
                0,
                1,
                req.into_vec(),
                &mut BinWriter::new(),
            )
            .0
        })
        .unwrap();
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(cas), Err(DataError::NotLeader { .. })));
    server.shutdown();
}

/// A delivery confirmed in a later term is refused and the message is given back at once, not
/// hidden until its visibility timeout.
#[test]
fn a_delivery_whose_barrier_lands_in_a_later_term_is_refused_and_given_back() {
    let (log, server, mut c, q) = setup(ObjectKind::Queue);
    c.queue_put_batch(q, &["first"], true).unwrap();
    let svc = server.service().clone();
    let get = thread::Builder::new()
        .name("prepared-read".into())
        .spawn(move || {
            let mut req = BinWriter::new();
            req.write_u64(q);
            req.write_str("a");
            req.write_u32(1);
            req.write_u32(0);
            req.write_u64(60000);
            req.write_u8(0);
            svc.dispatch_frame(
                Opcode::QueueGet,
                0,
                1,
                req.into_vec(),
                &mut BinWriter::new(),
            )
            .0
        })
        .unwrap();
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(get), Err(DataError::NotLeader { .. })));
    let again = c.queue_get(q, "b", 1, 0, 60000, false).unwrap();
    server.shutdown();
    assert_eq!(
        again.len(),
        1,
        "the refused delivery kept the message hidden"
    );
}

/// The same for a caller outside dispatch, which has no final barrier behind it: an open of
/// an existing name is confirmed in the term it was looked up in.
#[test]
fn an_open_of_an_existing_name_outside_dispatch_is_confirmed_in_its_term() {
    let (log, server, _, oid) = setup(ObjectKind::Counter);
    let svc = server.service().clone();
    let open = thread::Builder::new()
        .name("prepared-read".into())
        .spawn(move || {
            svc.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "test", "obj"))
                .map(|resp| resp.object_id)
        })
        .unwrap();
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    let opened = join(open);
    server.shutdown();
    assert!(
        matches!(opened, Err(DataError::NotLeader { .. })),
        "object {oid}: {opened:?}"
    );
}

fn named_fetch(svc: Arc<DataService>, ring: u64) -> thread::JoinHandle<Result<(), DataError>> {
    thread::Builder::new()
        .name("prepared-read".into())
        .spawn(move || {
            let mut req = BinWriter::new();
            req.write_u64(ring);
            req.write_str("r");
            req.write_u64(u64::MAX);
            req.write_u32(1);
            req.write_u32(1024);
            req.write_u32(0);
            svc.dispatch_frame(
                Opcode::RingFetch,
                0,
                1,
                req.into_vec(),
                &mut BinWriter::new(),
            )
            .0
        })
        .unwrap()
}

/// A fetch with a named reader on a ring homed in another region is answered by that region,
/// which has moved the cursor. The answer does not rest on this member's catalog, so a change
/// of term here does not drop it: a refusal would have the client fetch again and skip an item.
#[test]
fn a_forwarded_fetch_keeps_its_answer_when_the_term_changes_here() {
    let home = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::new(DataService::in_memory()),
    )
    .unwrap()
    .with_reaper(false)
    .spawn();
    let mut at_home = client(&home);
    let log = Arc::new(ScheduledLog::default());
    log.term.store(1, Ordering::Release);
    let cfg = DataServiceConfig {
        region_name: "away".into(),
        remote_regions: [("local".into(), home.bound_addr().to_string())].into(),
        ..Default::default()
    };
    let svc = Arc::new(
        DataService::open(cfg, log.clone(), Arc::new(MemoryStore::new()), log.clone()).unwrap(),
    );
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .unwrap()
        .with_reaper(false)
        .spawn();
    let mut req = CreateOrOpenReq::named(ObjectKind::Ring, "test", "remote-ring");
    req.consistency = rvisor_infra_data::Consistency::Global;
    req.home_region = "local".into();
    let ring = client(&server).create_or_open(&req).unwrap().object_id;
    let ring_at_home = at_home
        .open_object("test", "remote-ring", None)
        .unwrap()
        .object_id;
    at_home
        .ring_append_batch(ring_at_home, &["a", "b"], true)
        .unwrap();
    at_home.ring_seek(ring_at_home, "r", 0).unwrap();

    let fetch = named_fetch(server.service().clone(), ring);
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    let answer = join(fetch);
    let next = at_home
        .ring_fetch(ring_at_home, "r", u64::MAX, 1, 1024, 0)
        .unwrap()
        .items[0]
        .seq;
    server.shutdown();
    home.shutdown();
    assert!(answer.is_ok(), "{answer:?}");
    assert_eq!(next, 1);
}

/// The same fetch on a ring this member holds: the cursor moved here, so the read is not
/// refused as if nothing had happened; its outcome is unknown.
#[test]
fn a_fetch_that_moved_its_cursor_is_not_refused_as_not_applied() {
    let (log, server, _, ring) = setup(ObjectKind::Ring);
    let fetch = named_fetch(server.service().clone(), ring);
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    let answer = join(fetch);
    server.shutdown();
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
}

/// A linearizable read that found this member a follower is refused, though an election has
/// made it the leader by the time it looks again.
#[test]
fn a_read_that_found_a_follower_is_refused_though_the_member_leads_by_then() {
    let (log, server, _, oid) = setup(ObjectKind::Counter);
    let svc = server.service().clone();
    let read = thread::Builder::new()
        .name("delayed-follower".into())
        .spawn(move || {
            let mut out = BinWriter::new();
            svc.dispatch_frame(
                Opcode::CounterGet,
                0,
                1,
                oid.to_le_bytes().to_vec(),
                &mut out,
            )
            .0
        })
        .unwrap();
    wait_for(&log.follower_path);
    log.resume_follower.store(true, Ordering::Release);
    assert!(matches!(join(read), Err(DataError::NotLeader { .. })));
    server.shutdown();
}

#[test]
fn an_explicit_sync_does_not_report_a_write_that_arrived_during_its_walk() {
    let (log, server, mut first, a) = setup(ObjectKind::Counter);
    *log.next_action.lock().unwrap() = Action::HoldReceipt;
    let add_a = thread::spawn(move || first.counter_add(a, 1, true));
    wait_for(&log.entered);
    let svc = server.service().clone();
    let sync = thread::spawn(move || svc.sync_from_log());
    // The walk is asleep on the first counter.
    thread::sleep(Duration::from_millis(200));
    let mut c = client(&server);
    let b = c
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "test",
            "later",
        ))
        .unwrap()
        .object_id;
    *log.next_action.lock().unwrap() = Action::HoldSecondReceipt;
    let mut c1 = client(&server);
    let add_b1 = thread::spawn(move || c1.counter_add(b, 1, true));
    wait_for(&log.second_entered);
    let first_b = log.last_index();
    // The second add to the new counter publishes its index and waits behind the first.
    let add_b2 = thread::spawn(move || c.counter_add(b, 1, true));
    let until = Instant::now() + Duration::from_secs(8);
    while !log.subsequent_submit.load(Ordering::Acquire) {
        assert!(Instant::now() < until, "the second add was never submitted");
        thread::sleep(Duration::from_millis(1));
    }
    thread::sleep(Duration::from_millis(50));
    log.release.store(true, Ordering::Release);
    let index = join(sync).unwrap();
    let mut out = BinWriter::new();
    server
        .service()
        .dispatch_frame(
            Opcode::CounterGet,
            FLAG_STALE_OK,
            1,
            b.to_le_bytes().to_vec(),
            &mut out,
        )
        .0
        .unwrap();
    let value = BinReader::new(out.as_slice()).read_i64().unwrap();
    log.release_second.store(true, Ordering::Release);
    join(add_a).unwrap();
    join(add_b1).unwrap();
    join(add_b2).unwrap();
    server.shutdown();
    assert_eq!(value, 0, "the new counter's adds are still waiting");
    assert!(
        index < first_b,
        "sync reported {index}, at or past an add at {first_b} that no object has applied"
    );
}

#[test]
fn an_open_is_not_handed_the_id_of_a_creation_that_did_not_commit() {
    let (log, server, mut c, oid) = setup_server(ObjectKind::Dict, true, false);
    log.hold_serial.store(true, Ordering::Release);
    let mut first = client(&server);
    let req = CreateOrOpenReq::named(ObjectKind::Dict, "test", "provisional");
    let copy = req.clone();
    let creating = thread::spawn(move || first.create_or_open(&copy));
    wait_for(&log.entered);
    // The name is in the catalog and its CREATE is not in the log.
    assert!(matches!(
        c.open_object("test", "provisional", None),
        Err(DataError::NotFound(_))
    ));
    let listed = c.list_objects("test", None).unwrap();
    assert!(listed.iter().all(|o| o.name != "provisional"));
    let mut opener = client(&server);
    let waits = server.service().durable_timing().gate_waits;
    let opening = thread::spawn(move || opener.create_or_open(&req));
    // The creator holds the gate. Only the opener can start another gate wait.
    let until = Instant::now() + Duration::from_secs(5);
    while server.service().durable_timing().gate_waits == waits && !opening.is_finished() {
        assert!(
            Instant::now() < until,
            "opener did not reach the creation gate"
        );
        thread::sleep(Duration::from_millis(1));
    }
    let reached_gate = server.service().durable_timing().gate_waits > waits;
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(creating), Err(DataError::NotLeader { .. })));
    let opened = join(opening);
    let replacement = c
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "test",
            "unrelated",
        ))
        .unwrap();
    assert_eq!(replacement.object_id, oid + 1);
    let put = opened
        .as_ref()
        .ok()
        .map(|handle| c.dict_put(handle.object_id, &[("key", "value")], true));
    let len = c.dict_len(replacement.object_id, false).unwrap();
    server.shutdown();
    assert_eq!(len, 0, "put through the provisional handle: {put:?}");
    assert!(
        matches!(opened, Err(DataError::NotLeader { .. })),
        "{opened:?}"
    );
    assert!(
        reached_gate,
        "opener returned before reaching the creation gate"
    );
}

#[test]
fn a_pending_name_does_not_require_another_scan_page() {
    let (log, server, mut c, oid) = setup_server(ObjectKind::Dict, true, false);
    let mut first = client(&server);
    log.hold_serial.store(true, Ordering::Release);
    let creating = thread::spawn(move || {
        first.create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "test", "zz"))
    });
    wait_for(&log.entered);
    let page = c.object_scan("test", None, "", None, 1).unwrap();
    log.release.store(true, Ordering::Release);
    join(creating).unwrap();
    server.shutdown();

    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].object_id, oid);
    assert_eq!(page.cursor, "obj");
    assert!(page.done, "only the pending name follows the visible row");
}

#[test]
fn a_replicated_log_without_an_actor_round_refuses_the_parked_head_barrier() {
    let (log, _server, mut client, id) = setup_server(ObjectKind::Counter, false, false);
    log.hold_receipt_unresolved.store(true, Ordering::Release);
    *log.next_action.lock().unwrap() = Action::HoldCommit;
    assert!(matches!(
        client.counter_add(id, 1, true),
        Err(DataError::Timeout(_))
    ));
    assert!(log.linearize_barrier().is_ok());
    assert!(matches!(
        client.counter_get(id, false),
        Err(DataError::Timeout(_))
    ));
}

#[test]
fn an_ack_retry_times_out_until_the_prior_removal_releases_its_pin() {
    let (log, _s, mut c, q) = setup_server(ObjectKind::Queue, false, false);
    c.queue_put_batch(q, &["only"], true).unwrap();
    let did = c.queue_get(q, "worker", 1, 0, 60_000, false).unwrap()[0].delivery_id;
    let before = log.last_index();
    log.hold_receipt_unresolved.store(true, Ordering::Release);
    *log.next_action.lock().unwrap() = Action::HoldCommit;
    assert!(matches!(
        c.queue_ack(q, &[did], true),
        Err(DataError::Timeout(_))
    ));
    log.refuse_on_barrier.store(true, Ordering::Release);
    let first_retry = c.queue_ack(q, &[did], true);
    assert!(log.ack_refused.load(Ordering::Acquire));
    assert_eq!(log.last_index(), before);
    let second_retry = c.queue_ack(q, &[did], true);
    assert!(
        matches!(first_retry, Err(DataError::Timeout(_))),
        "{first_retry:?}"
    );
    assert_eq!(second_retry.unwrap(), 1);
}

#[test]
fn a_stale_tick_cannot_unlink_a_current_term_put() {
    let (log, server, mut c, _) = setup_server(ObjectKind::Dict, true, false);
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Dict, "test", 0);
    req.ttl_ms = 10;
    let oid = c.create_or_open(&req).unwrap().object_id;
    let base = log.last_index();
    log.clock_ms.store(100, Ordering::Release);
    let svc = server.service().clone();
    let old = thread::Builder::new()
        .name("old-standalone-tick".into())
        .spawn(move || svc.tick_reaper())
        .unwrap();
    wait_for(&log.snapshot_taken);
    log.term.store(2, Ordering::Release);
    assert_eq!(recover(&server), base);
    let put = prepared_dict_put(&server, oid);
    wait_for(&log.entered);
    log.release_snapshot.store(true, Ordering::Release);
    join(old);
    let after_tick = log.last_index();
    log.release.store(true, Ordering::Release);
    let result = join(put);
    let after_put = log.last_index();
    let live = c.dict_len(oid, false);
    recover(&server);
    let replay = c.dict_len(oid, false);
    server.shutdown();
    result.unwrap();
    assert_eq!((after_tick, after_put), (base, base + 1));
    assert_eq!((live.unwrap(), replay.unwrap()), (1, 1));
}

#[test]
fn a_commit_discarded_during_submission_keeps_its_unknown_status() {
    let (log, server, client, id) = setup_server(ObjectKind::Counter, false, false);
    drop(client);
    let before = log.last_index();
    *log.next_action.lock().unwrap() = Action::HoldAfterCommit;
    let service = server.service().clone();
    let write = thread::Builder::new()
        .name("discard-during-submit".into())
        .spawn(move || {
            let mut req = BinWriter::new();
            req.write_u64(id);
            req.write_i64(1);
            service
                .dispatch_frame(
                    Opcode::CounterAdd,
                    0,
                    1,
                    req.into_vec(),
                    &mut BinWriter::new(),
                )
                .0
        })
        .unwrap();
    wait_for(&log.entered);
    assert_eq!(log.last_index(), before + 1);
    server.shutdown();
    log.release.store(true, Ordering::Release);
    let err = join(write).unwrap_err();
    assert_eq!(err.status_code(), rvisor_infra_data::StatusCode::Timeout);
}

/// The other direction: a refusal the log gave before appending stays that refusal, though the
/// barrier behind the request fails.
#[test]
fn a_definite_enqueue_refusal_is_not_replaced_by_the_barriers_error() {
    let (log, server, mut client, id) = setup_server(ObjectKind::Counter, true, false);
    let before = log.last_index();
    *log.next_action.lock().unwrap() = Action::RefuseBeforeAppend;
    let err = client.counter_add(id, 1, true).unwrap_err();
    log.stop_barrier.store(false, Ordering::Release);
    assert_eq!(
        err.status_code(),
        rvisor_infra_data::StatusCode::InvalidArgument
    );
    assert_eq!(log.last_index(), before);
    assert_eq!(client.counter_get(id, false).unwrap(), 0);
    server.shutdown();
}

#[test]
fn tokenless_enqueue_timeout_preserves_the_unknown_outcome() {
    let (log, server, mut client, id) = setup_server(ObjectKind::Counter, true, false);
    *log.next_action.lock().unwrap() = Action::TimeoutAfterAppend;
    let err = client.counter_add(id, 1, true).unwrap_err();
    log.stop_barrier.store(false, Ordering::Release);
    recover(&server);
    assert_eq!(client.counter_get(id, false).unwrap(), 1);
    assert_eq!(err.status_code(), rvisor_infra_data::StatusCode::Timeout);
}
