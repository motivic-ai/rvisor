#![forbid(unsafe_code)]

//! Controlled service schedules. Publishing a committed entry and delivering its receipt
//! are separate events, just as they are on the Raft actor and request threads.
use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BinReader, BinWriter, CreateOrOpenReq, DataClient, DataError, DataLog, DataLogEntry,
    DataRaftStateMachine, DataServer, DataServerHandle, DataService, DataServiceConfig,
    FLAG_STALE_OK, ListenEndpoint, LockMode, ManualClock, ObjectKind, Opcode,
};
use rvisor_protocol::{JobId, LeaderTerm};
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
    timeout_serial: AtomicBool,
    allow_rejected_apply: AtomicBool,
    panic_before_append: AtomicBool,
    fail_barrier: AtomicBool,
    advance_after_append: AtomicBool,
    advance_at_barrier: AtomicBool,
    clock_ms: AtomicU64,
    hold_dependent: AtomicBool,
    dependent_entered: AtomicBool,
    release_dependent: AtomicBool,
    refuse_actor_read: AtomicBool,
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
    fn actor_read_index(&self) -> Result<u64, DataError> {
        if self.refuse_actor_read.load(Ordering::Acquire) {
            return Err(DataError::NotLeader {
                leader_addr: String::new(),
                msg: "actor read refused".into(),
            });
        }
        if self.is_replicated() {
            return Err(DataError::Timeout(
                "log cannot order a read with a parked receipt".into(),
            ));
        }
        self.linearize_barrier()
    }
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
        if thread::current().name() == Some("swept-get-delete") {
            self.snapshot_taken.store(true, Ordering::Release);
            hold(&self.release_snapshot);
        }
        assert!(
            !self.panic_before_append.swap(false, Ordering::AcqRel),
            "pre-append panic"
        );
        self.park_serial();
        if term != self.leader_term() || self.fail_serial.swap(false, Ordering::AcqRel) {
            return Err(DataError::NotLeader {
                leader_addr: String::new(),
                msg: "stale term".into(),
            });
        }
        let index = self.append(payload)?;
        if self.timeout_serial.swap(false, Ordering::AcqRel) {
            return Err(DataError::Timeout("serial append timed out".into()));
        }
        if self.advance_after_append.swap(false, Ordering::AcqRel) {
            self.term.fetch_add(1, Ordering::AcqRel);
        }
        Ok(index)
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
        if thread::current().name() == Some("swept-get-delete") {
            self.dependent_entered.store(true, Ordering::Release);
        }
        if thread::current().name() == Some("deadline-predecessor-wait") {
            self.second_entered.store(true, Ordering::Release);
            return Duration::from_secs(5);
        }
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
        if token == 0 {
            return Ok(0); // The prefixed enqueue already returned its committed index.
        }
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
        // A direct creator checks replication twice at admission, then after publishing
        // the name when deciding whether it needs a creation record.
        // A dispatched creator reaches the same point on its fifth replication query.
        if let Some(park_at) = match thread::current().name() {
            Some("publishing-create") => Some(3),
            Some("publishing-wire-create") => Some(5),
            _ => None,
        } {
            let n = CALLS.get() + 1;
            CALLS.set(n);
            if n == park_at {
                self.entered.store(true, Ordering::Release);
                hold(&self.release);
            }
        }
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
        if thread::current().name() == Some("timed-out-lease") {
            self.second_entered.store(true, Ordering::Release);
            hold(&self.release_second);
            return Err(DataError::Timeout("leadership barrier timed out".into()));
        }
        if thread::current().name() == Some("unconfirmed-get") {
            self.second_entered.store(true, Ordering::Release);
            hold(&self.release_second);
        }
        if thread::current().name() == Some("prepared-read") {
            self.entered.store(true, Ordering::Release);
            hold(&self.release);
            if self.fail_barrier.load(Ordering::Acquire) {
                return Err(DataError::NotLeader {
                    leader_addr: String::new(),
                    msg: "barrier refused".into(),
                });
            }
        }
        if self.advance_at_barrier.swap(false, Ordering::AcqRel) {
            self.term.fetch_add(1, Ordering::AcqRel);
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
            let resp = sm.apply(e.index, e.term, &e.payload);
            if !self.allow_rejected_apply.load(Ordering::Acquire) {
                assert!(resp.is_empty());
            } else {
                assert!(sm.stopped_at().is_none());
            }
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
    let slots = [rvisor_infra_data::CounterDeltaSlot {
        region_id: 2,
        pos: 7,
        neg: 0,
    }];
    // While the preceding add is still pending, logged SyncCounterDelta refuses immediately
    // with TxConflict instead of blocking; once the add settles, retry merges after it.
    assert!(matches!(
        client(&server).sync_counter_delta("test", "obj", 2, &slots),
        Err(DataError::TxConflict(_))
    ));
    assert_eq!(log.last_index(), before);
    log.release.store(true, Ordering::Release);
    assert_eq!(join(add).unwrap(), 1);
    let merged = client(&server)
        .sync_counter_delta("test", "obj", 2, &slots)
        .unwrap();
    assert_eq!(merged, 8);
    assert_eq!(log.last_index(), before + 1);
}

#[test]
fn dict_delta_follows_pending_put() {
    let (log, server, mut writer, oid) = setup(ObjectKind::Dict);
    *log.next_action.lock().unwrap() = Action::HoldReceipt;
    let put = thread::spawn(move || writer.dict_put(oid, &[("key", "local")], true));
    wait_for(&log.entered);
    let deltas = [rvisor_infra_data::DictDeltaEntry {
        key: b"key".to_vec(),
        deleted: false,
        hlc_ms: 1,
        logical: 0,
        region_id: 2,
        value: b"remote".to_vec(),
    }];
    // While the preceding put is still pending, logged SyncDictDelta refuses immediately with
    // TxConflict; once the put settles, retry sees it and the older remote version loses.
    assert!(matches!(
        client(&server).sync_dict_delta("test", "obj", 2, &deltas),
        Err(DataError::TxConflict(_))
    ));
    log.release.store(true, Ordering::Release);
    join(put).unwrap();
    let merged = client(&server)
        .sync_dict_delta("test", "obj", 2, &deltas)
        .unwrap();
    assert_eq!(merged, 0);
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
    let waits = server.service().durable_timing().gate_waits;
    let opening = thread::spawn(move || {
        writer.create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "test", "new"))
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.service().durable_timing().gate_waits == waits
        && !opening.is_finished()
        && Instant::now() < deadline
    {
        thread::yield_now();
    }
    let waiting = server.service().durable_timing().gate_waits > waits && !opening.is_finished();
    log.fail_serial.store(true, Ordering::Release);
    log.release.store(true, Ordering::Release);
    let created = join(create);
    let opened = join(opening);
    assert!(waiting);
    assert!(matches!(created, Err(DataError::NotLeader { .. })));
    assert!(
        matches!(&opened, Err(DataError::NotLeader { msg, .. }) if msg == "the object's creation is not confirmed"),
        "{opened:?}"
    );
    assert_eq!(log.last_index(), 1);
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
    // While the committed add is still pending apply, an empty replicated SyncCounterDelta
    // refuses immediately with TxConflict rather than returning a stale value or blocking.
    assert!(matches!(
        client(&server).sync_counter_delta("test", "obj", 2, &[]),
        Err(DataError::TxConflict(_))
    ));
    log.release.store(true, Ordering::Release);
    join(add).unwrap();
    let value = client(&server)
        .sync_counter_delta("test", "obj", 2, &[])
        .unwrap();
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

fn leased_get(
    svc: Arc<DataService>,
    q: u64,
    thread_name: &str,
) -> thread::JoinHandle<Result<(), DataError>> {
    thread::Builder::new()
        .name(thread_name.into())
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
        .unwrap()
}

#[test]
fn a_refused_delivery_is_given_back_when_its_ack_is_refused() {
    let (log, server, mut c, q) = setup_server(ObjectKind::Queue, false, false);
    c.queue_put_batch(q, &["seed", "give back"], true).unwrap();
    let seed = c.queue_get(q, "seed", 1, 0, 60000, false).unwrap()[0].delivery_id;
    assert_eq!(c.queue_ack(q, &[seed], true).unwrap(), 1);
    let get = leased_get(server.service().clone(), q, "unconfirmed-get");
    wait_for(&log.second_entered);
    *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
    let mut other = client(&server);
    let ack = thread::spawn(move || other.queue_ack(q, &[seed + 1], true));
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release_second.store(true, Ordering::Release);
    let delivery = join(get);
    log.release.store(true, Ordering::Release);
    let acknowledgement = join(ack);
    assert!(
        matches!(delivery, Err(DataError::NotLeader { .. })),
        "{delivery:?}"
    );
    assert!(
        matches!(acknowledgement, Err(DataError::NotLeader { .. })),
        "{acknowledgement:?}"
    );
    let stats = c.queue_stats(q).unwrap();
    assert_eq!((stats.queued, stats.in_flight), (1, 0));
    let items = c.queue_get(q, "retry", 1, 0, 60000, false).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].payload, b"give back");
}

#[test]
fn refusing_an_ack_after_the_delivery_expires_does_not_redeliver_it() {
    let (log, server, mut writer, q) = setup_server(ObjectKind::Queue, false, false);
    writer
        .queue_put_batch_with_max_wait(q, &["only"], 15, true)
        .unwrap();
    let get = leased_get(server.service().clone(), q, "unconfirmed-get");
    wait_for(&log.second_entered);
    *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
    let mut other = client(&server);
    thread::scope(|scope| {
        let ack = scope.spawn(move || other.queue_ack(q, &[1], true));
        wait_for(&log.entered);
        log.term.store(2, Ordering::Release);
        log.release_second.store(true, Ordering::Release);
        assert!(matches!(join(get), Err(DataError::NotLeader { .. })));
        log.clock_ms.store(50, Ordering::Release);
        log.release.store(true, Ordering::Release);
        assert!(matches!(
            ack.join().unwrap(),
            Err(DataError::NotLeader { .. })
        ));
    });
    let stats = writer.queue_stats(q).unwrap();
    assert_eq!(
        (
            stats.queued,
            stats.in_flight,
            stats.total_expired,
            stats.total_redelivered
        ),
        (0, 0, 1, 0)
    );
}

/// A delivery confirmed in a later term is refused and the message is given back at once, not
/// hidden until its visibility timeout.
#[test]
fn a_delivery_whose_barrier_lands_in_a_later_term_is_refused_and_given_back() {
    let (log, server, mut c, q) = setup(ObjectKind::Queue);
    c.queue_put_batch(q, &["first"], true).unwrap();
    let get = leased_get(server.service().clone(), q, "prepared-read");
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

#[test]
fn different_kind_opener_refuses_a_pending_name_before_checking_its_kind() {
    let (log, server, mut client, _) = setup_server(ObjectKind::Counter, true, false);
    let before = log.last_index();
    let svc = server.service().clone();
    let publisher = thread::Builder::new()
        .name("publishing-wire-create".into())
        .spawn(move || {
            let mut body = BinWriter::new();
            CreateOrOpenReq::named(ObjectKind::Dict, "test", "pending").encode(&mut body);
            svc.dispatch_frame(
                Opcode::CreateOrOpenObject,
                0,
                1,
                body.into_vec(),
                &mut BinWriter::new(),
            )
            .0
        })
        .unwrap();
    wait_for(&log.entered);
    log.advance_after_append.store(true, Ordering::Release);
    let opener = client.create_or_open(&CreateOrOpenReq::named(
        ObjectKind::Counter,
        "test",
        "pending",
    ));
    let pending_index = log.last_index();
    let hidden = client.open_object("test", "pending", None);
    log.release.store(true, Ordering::Release);
    let created = join(publisher);
    assert_eq!(pending_index, before);
    assert!(matches!(hidden, Err(DataError::NotFound(_))));
    assert!(
        matches!(&opener, Err(DataError::NotLeader { msg, .. }) if msg == "the object's creation is not confirmed"),
        "{opener:?}"
    );
    created.unwrap();
    assert_eq!(log.last_index(), before + 1);
    assert!(matches!(
        client.create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "test",
            "pending"
        )),
        Err(DataError::KindMismatch(_))
    ));
}

#[test]
fn an_empty_get_that_reaped_a_message_reports_unknown_across_terms() {
    for (auto_ack, during_wait) in [(false, false), (true, false), (false, true), (true, true)] {
        let (log, server, mut client, q) = setup_server(ObjectKind::Queue, true, false);
        client
            .queue_put_batch_with_max_wait(q, &["ttl"], 10, true)
            .unwrap();
        if during_wait {
            // Only the expired visibility lease can wake this empty queue.
            assert_eq!(
                client.queue_get(q, "first", 1, 0, 10, false).unwrap().len(),
                1
            );
        } else {
            log.clock_ms.store(20, Ordering::Release);
        }
        let mut body = BinWriter::new();
        body.write_u64(q);
        body.write_str("reader");
        body.write_u32(1);
        body.write_u32(if during_wait { 200 } else { 0 });
        body.write_u64(60_000);
        body.write_u8(u8::from(auto_ack));
        let get = prepared_frame(server.service().clone(), Opcode::QueueGet, body.into_vec());
        if during_wait {
            let until = Instant::now() + Duration::from_secs(5);
            while !server.service().queue_has_waiters(q) {
                assert!(Instant::now() < until, "get did not reach its wait");
                thread::sleep(Duration::from_millis(1));
            }
            log.clock_ms.store(20, Ordering::Release);
        }
        wait_for(&log.entered);
        log.clock_ms.store(0, Ordering::Release);
        let stats = client.queue_stats(q).unwrap();
        assert_eq!(
            (stats.queued, stats.in_flight, stats.total_expired),
            (0, 0, 1)
        );
        log.term.store(2, Ordering::Release);
        log.release.store(true, Ordering::Release);
        let answer = join(get);
        assert!(
            matches!(answer, Err(DataError::Timeout(_))),
            "auto_ack={auto_ack}, during_wait={during_wait}: {answer:?}"
        );
    }
}

#[test]
fn a_lease_that_reaped_an_earlier_delivery_reports_unknown_across_terms() {
    let (log, server, mut c, q) = setup_server(ObjectKind::Queue, true, false);
    c.queue_put_batch(q, &["only"], true).unwrap();
    assert_eq!(c.queue_get(q, "first", 1, 0, 10, false).unwrap().len(), 1);
    log.clock_ms.store(20, Ordering::Release);
    let get = leased_get(server.service().clone(), q, "prepared-read");
    wait_for(&log.entered);
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    let answer = join(get);
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
}

#[test]
fn a_get_at_its_deadline_times_out_while_its_predecessor_remains_unresolved() {
    let (log, _server, mut c, q) = setup_server(ObjectKind::Queue, false, false);
    log.hold_receipt_unresolved.store(true, Ordering::Release);
    *log.next_action.lock().unwrap() = Action::HoldCommit;
    assert!(matches!(
        c.queue_put_batch(q, &["held"], true),
        Err(DataError::Timeout(_))
    ));
    for _ in 0..2 {
        let answer = c.queue_get(q, "reader", 1, 10, 60_000, true);
        assert!(
            matches!(&answer, Err(DataError::Timeout(msg)) if msg == "waiting for a preceding durable write"),
            "{answer:?}"
        );
    }
}

#[test]
fn a_timed_out_lease_and_refused_ack_expire_at_pin_release() {
    let (log, s, mut c, q) = setup_server(ObjectKind::Queue, true, false);
    c.queue_put_batch(q, &["seed"], true).unwrap();
    let seed = c.queue_get(q, "a", 1, 0, 60000, false).unwrap()[0].delivery_id;
    assert_eq!(c.queue_ack(q, &[seed], true).unwrap(), 1);
    c.queue_put_batch_with_max_wait(q, &["short"], 10, true)
        .unwrap();
    let get = leased_get(s.service().clone(), q, "timed-out-lease");
    wait_for(&log.second_entered);
    *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
    let mut b = client(&s);
    let ack = thread::spawn(move || b.queue_ack(q, &[seed + 1], true));
    wait_for(&log.entered);
    log.release_second.store(true, Ordering::Release);
    assert!(matches!(join(get), Err(DataError::Timeout(_))));
    log.clock_ms.store(20, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(ack), Err(DataError::NotLeader { .. })));
    let st = c.queue_stats(q).unwrap();
    assert_eq!(
        (
            st.queued,
            st.in_flight,
            st.total_expired,
            st.total_redelivered
        ),
        (0, 0, 1, 0)
    );
}

#[test]
fn dispatch_clears_the_confirmation_left_by_a_direct_create() {
    let (log, server, _, _) = setup_server(ObjectKind::Counter, true, false);
    let svc = server.service();
    let created = svc
        .create_or_open_internal(CreateOrOpenReq::named(
            ObjectKind::Counter,
            "test",
            "direct",
        ))
        .unwrap();
    log.advance_at_barrier.store(true, Ordering::Release);
    let answer = svc
        .dispatch_frame(
            Opcode::DeleteObject,
            0,
            1,
            (created.object_id + 1).to_le_bytes().to_vec(),
            &mut BinWriter::new(),
        )
        .0;
    assert!(
        matches!(answer, Err(DataError::NotLeader { .. })),
        "{answer:?}"
    );
}

#[test]
fn missing_counter_is_refused_during_same_term_recovery() {
    let (log, server, _, oid) = setup_server(ObjectKind::Counter, true, false);
    let mut add = BinWriter::new();
    add.write_u64(oid + 1);
    add.write_i64(1);
    let frame = prepared_frame(server.service().clone(), Opcode::CounterAdd, add.into_vec());
    wait_for(&log.entered);
    log.hold_snapshot.store(true, Ordering::Release);
    let svc = server.service().clone();
    let sync = thread::spawn(move || svc.recover_leadership());
    wait_for(&log.snapshot_taken);
    log.release.store(true, Ordering::Release);
    let answer = join(frame);
    log.release_snapshot.store(true, Ordering::Release);
    join(sync).unwrap();
    assert!(
        matches!(answer, Err(DataError::NotLeader { .. })),
        "{answer:?}"
    );
}

fn prepared_frame(
    svc: Arc<DataService>,
    op: Opcode,
    body: Vec<u8>,
) -> thread::JoinHandle<Result<Vec<u8>, DataError>> {
    thread::Builder::new()
        .name("prepared-read".into())
        .spawn(move || {
            let mut out = BinWriter::new();
            svc.dispatch_frame(op, 0, 1, body, &mut out).0?;
            Ok(out.into_vec())
        })
        .unwrap()
}

fn forwarding_member(home: &DataServerHandle) -> (Arc<ScheduledLog>, Arc<DataService>) {
    let log = Arc::new(ScheduledLog::default());
    log.term.store(1, Ordering::Release);
    let cfg = DataServiceConfig {
        region_name: "away".into(),
        remote_regions: [("local".into(), home.bound_addr().to_string())].into(),
        ..Default::default()
    };
    let svc =
        DataService::open(cfg, log.clone(), Arc::new(MemoryStore::new()), log.clone()).unwrap();
    svc.recover_leadership().unwrap();
    (log, Arc::new(svc))
}

/// An ephemeral create already committed at home must never invite a retry when the
/// forwarding member cannot confirm its proxy, whether at publication or at its final barrier.
#[test]
fn a_remote_create_whose_proxy_cannot_be_confirmed_has_unknown_outcome() {
    for before_publication in [false, true] {
        let (home_log, home, mut at_home, _) = setup_server(ObjectKind::Counter, true, false);
        let (log, away) = forwarding_member(&home);
        let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Dict, "remote-create", 0);
        req.consistency = rvisor_infra_data::Consistency::Global;
        req.home_region = "local".into();
        let mut body = BinWriter::new();
        req.encode(&mut body);
        let body = body.into_vec();
        let before = home_log.last_index();
        home_log
            .hold_serial
            .store(before_publication, Ordering::Release);
        let create = prepared_frame(away.clone(), Opcode::CreateOrOpenObject, body.clone());
        if before_publication {
            wait_for(&home_log.entered);
            log.term.store(2, Ordering::Release);
            away.recover_leadership().unwrap();
            home_log.release.store(true, Ordering::Release);
            // A handler Timeout bypasses the final barrier.
            log.release.store(true, Ordering::Release);
        } else {
            wait_for(&log.entered);
            assert_eq!(
                at_home.list_objects("remote-create", None).unwrap().len(),
                1
            );
            log.term.store(2, Ordering::Release);
            log.release.store(true, Ordering::Release);
        }
        let answer = join(create);
        if matches!(answer, Err(DataError::NotLeader { .. })) {
            away.dispatch_frame(
                Opcode::CreateOrOpenObject,
                0,
                2,
                body,
                &mut BinWriter::new(),
            )
            .0
            .unwrap();
        }
        let objects = at_home.list_objects("remote-create", None).unwrap();
        assert_eq!(
            (objects.len(), home_log.last_index()),
            (1, before + 1),
            "{answer:?}"
        );
        assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
        assert_eq!(log.entered.load(Ordering::Acquire), !before_publication);
        home.shutdown();
    }
}

/// A direct caller also confirms a remote proxy, including when another creator won the
/// second name lookup while the home was processing CREATE.
#[test]
fn a_direct_remote_open_confirms_its_local_handle() {
    for race in [false, true] {
        let (home_log, home, mut at_home, _) = setup_server(ObjectKind::Counter, true, false);
        let (log, away) = forwarding_member(&home);
        let mut req = CreateOrOpenReq::named(ObjectKind::Dict, "test", "race");
        req.consistency = rvisor_infra_data::Consistency::Global;
        req.home_region = "local".into();
        home_log.hold_serial.store(true, Ordering::Release);
        let svc = away.clone();
        let open = thread::spawn(move || svc.create_or_open_internal(req));
        wait_for(&home_log.entered);
        if race {
            away.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Dict, "test", "race"))
                .unwrap();
        }
        log.advance_at_barrier.store(true, Ordering::Release);
        home_log.release.store(true, Ordering::Release);
        let answer = join(open);
        assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
        assert_eq!(
            at_home.open_object("test", "race", None).unwrap().kind,
            ObjectKind::Dict
        );
        home.shutdown();
    }
}

/// Once the home has answered, an unconfirmed racing local name cannot turn the
/// remote create into a clean refusal.
#[test]
fn a_refused_pending_open_after_a_home_create_reports_unknown() {
    let (home_log, home, mut at_home, _) = setup_server(ObjectKind::Dict, true, false);
    let (log, away) = forwarding_member(&home);
    let local = CreateOrOpenReq::named(ObjectKind::Dict, "test", "racing-create");
    let mut remote = local.clone();
    remote.consistency = rvisor_infra_data::Consistency::Global;
    remote.home_region = "local".into();
    let mut body = BinWriter::new();
    remote.encode(&mut body);
    home_log.hold_serial.store(true, Ordering::Release);
    let opener = away.clone();
    let open = thread::spawn(move || {
        opener
            .dispatch_frame(
                Opcode::CreateOrOpenObject,
                0,
                1,
                body.into_vec(),
                &mut BinWriter::new(),
            )
            .0
    });
    wait_for(&home_log.entered);
    let publisher = thread::Builder::new()
        .name("publishing-create".into())
        .spawn(move || away.create_or_open_internal(local))
        .unwrap();
    wait_for(&log.entered);
    let before = log.last_index();
    home_log.release.store(true, Ordering::Release);
    let answer = join(open);
    let pending = log.last_index();
    log.release.store(true, Ordering::Release);
    join(publisher).unwrap();
    assert_eq!((pending, log.last_index()), (before, before + 1));
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
    assert_eq!(
        at_home
            .open_object("test", "racing-create", None)
            .unwrap()
            .kind,
        ObjectKind::Dict
    );
    home.shutdown();
}

/// A successful later-term barrier preserves the count after another consumer gets the nacked
/// message. Losing the barrier leaves that same nack's outcome unknown.
#[test]
fn a_nack_after_redelivery_keeps_its_count_or_reports_unknown() {
    for fail in [false, true] {
        let (log, server, mut c, q) = setup_server(ObjectKind::Queue, true, false);
        c.queue_put_batch(q, &["m"], true).unwrap();
        let first = c.queue_get(q, "a", 1, 0, 60000, false).unwrap();
        let mut body = BinWriter::new();
        body.write_u64(q);
        body.write_u32(1);
        body.write_u64(first[0].delivery_id);
        let nack = prepared_frame(server.service().clone(), Opcode::QueueNack, body.into_vec());
        wait_for(&log.entered);
        let next = c.queue_get(q, "b", 1, 0, 60000, false).unwrap();
        assert_eq!(next[0].seq, first[0].seq);
        assert_ne!(next[0].delivery_id, first[0].delivery_id);
        log.term.store(2, Ordering::Release);
        log.fail_barrier.store(fail, Ordering::Release);
        log.release.store(true, Ordering::Release);
        let answer = join(nack);
        if fail {
            assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
        } else {
            assert_eq!(answer.unwrap(), 1u32.to_le_bytes());
        }
        server.shutdown();
    }
}

/// A same-term rebuild can clear the synchronized term while a read or mutation validates its
/// arguments. The validation status survives that rebuild, but remains fenced across an election.
#[test]
fn a_validation_error_survives_same_term_recovery() {
    let mut scan = BinWriter::new();
    scan.write_str("");
    scan.write_u8(0);
    scan.write_str("");
    scan.write_opt_str(None);
    scan.write_u32(1);
    for (op, body) in [
        (Opcode::ObjectScan, scan.into_vec()),
        (Opcode::CounterAdd, vec![]),
    ] {
        for changed in [false, true] {
            let (log, server, _, _) = setup_server(ObjectKind::Counter, true, false);
            let frame = prepared_frame(server.service().clone(), op, body.clone());
            wait_for(&log.entered);
            log.hold_snapshot.store(true, Ordering::Release);
            if changed {
                log.term.store(2, Ordering::Release);
            }
            let svc = server.service().clone();
            let sync = thread::spawn(move || svc.recover_leadership());
            wait_for(&log.snapshot_taken);
            log.release.store(true, Ordering::Release);
            let answer = join(frame);
            log.release_snapshot.store(true, Ordering::Release);
            join(sync).unwrap();
            server.shutdown();
            if changed {
                assert!(
                    matches!(answer, Err(DataError::NotLeader { .. })),
                    "{answer:?}"
                );
            } else if op == Opcode::ObjectScan {
                assert!(
                    matches!(answer, Err(DataError::InvalidArgument(_))),
                    "{answer:?}"
                );
            } else {
                assert!(
                    matches!(answer, Err(DataError::InvalidFrame(_))),
                    "{answer:?}"
                );
            }
        }
    }
}

/// A direct opener observes publication and fences its later existing-name answer.
#[test]
fn a_direct_opener_refuses_a_pending_name_and_confirms_after_publication() {
    let (log, server, _, _) = setup_server(ObjectKind::Dict, true, false);
    let before = log.last_index();
    let make = || CreateOrOpenReq::named(ObjectKind::Dict, "test", "pending");
    let svc = server.service().clone();
    let creator = thread::Builder::new()
        .name("publishing-create".into())
        .spawn(move || svc.create_or_open_internal(make()))
        .unwrap();
    wait_for(&log.entered);
    log.advance_after_append.store(true, Ordering::Release);
    let answer = server.service().create_or_open_internal(make());
    let pending = (log.last_index(), log.leader_term());
    log.release.store(true, Ordering::Release);
    let created = join(creator).unwrap();
    assert!(created.created);
    assert_eq!(pending, (before, LeaderTerm(1)));
    assert_eq!(
        (log.last_index(), log.leader_term()),
        (before + 1, LeaderTerm(2))
    );
    assert!(
        matches!(&answer, Err(DataError::NotLeader { msg, .. }) if msg == "the object's creation is not confirmed"),
        "{answer:?}"
    );
    server.service().recover_leadership().unwrap();
    log.advance_at_barrier.store(true, Ordering::Release);
    assert!(matches!(
        server.service().create_or_open_internal(make()),
        Err(DataError::NotLeader { .. })
    ));
    server.shutdown();
}

/// A forwarded add that commits once at home keeps the home's value when the forwarding
/// member's term advances while the request is in flight, without running a local barrier.
#[test]
fn a_forwarded_add_keeps_its_home_result_across_a_local_term_change() {
    let (home_log, home, mut at_home, _) = setup_server(ObjectKind::Counter, true, false);
    let (log, away) = forwarding_member(&home);
    let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "test", "remote-counter");
    req.consistency = rvisor_infra_data::Consistency::Global;
    req.home_region = "local".into();
    let proxy = away.create_or_open_internal(req).unwrap().object_id;
    let id = at_home
        .open_object("test", "remote-counter", None)
        .unwrap()
        .object_id;
    let before = home_log.last_index();
    *home_log.next_action.lock().unwrap() = Action::HoldReceipt;
    let mut body = BinWriter::new();
    body.write_u64(proxy);
    body.write_i64(9);
    let add = prepared_frame(away, Opcode::CounterAdd, body.into_vec());
    wait_for(&home_log.entered);
    log.term.store(2, Ordering::Release);
    home_log.release.store(true, Ordering::Release);
    assert_eq!(join(add).unwrap(), 9i64.to_le_bytes());
    assert!(!log.entered.load(Ordering::Acquire));
    assert_eq!(
        (
            at_home.counter_get(id, false).unwrap(),
            home_log.last_index()
        ),
        (9, before + 1)
    );
    home.shutdown();
}

/// Each unproposed catalog answer needs the term of its lookup, including zero-count batches
/// and repeated acknowledgments or subscriptions.
#[test]
fn catalog_observations_require_their_admission_term() {
    use rvisor_infra_data::{Caller, JobGrant};
    use rvisor_protocol::{Attempt, DataGrant, DataGrantEntry, JobId, PlacementEpoch};
    let (log, server, mut c, dict) = setup_server(ObjectKind::Dict, true, false);
    let svc = server.service();
    let mut create = |kind, name| {
        c.create_or_open(&CreateOrOpenReq::named(kind, "test", name))
            .unwrap()
    };
    let q = create(ObjectKind::Queue, "q").object_id;
    let ring = create(ObjectKind::Ring, "r").object_id;
    let future = create(ObjectKind::Future, "f");
    create(ObjectKind::Counter, "c");
    c.future_subscribe(future.object_id, future.read_token, "sub", 0)
        .unwrap();
    macro_rules! refused {
        ($call:expr) => {{
            svc.recover_leadership().unwrap();
            log.advance_at_barrier.store(true, Ordering::Release);
            let answer = $call;
            assert!(
                matches!(answer, Err(DataError::NotLeader { .. })),
                "{}: {answer:?}",
                stringify!($call)
            );
        }};
    }
    refused!(c.close_session(999));
    refused!(c.delete_object(999));
    refused!(c.ring_append_batch::<&str>(ring, &[], true));
    refused!(c.dict_put::<&str, &str>(dict, &[], true));
    refused!(c.dict_delete::<&str>(dict, &[], true));
    refused!(c.dict_clear(dict, true));
    refused!(c.dict_cas(dict, b"k", Some(b"other"), None, true));
    refused!(c.queue_ack(q, &[999], true));
    for auto_ack in [false, true] {
        refused!(c.queue_get(q, "reader", 1, 0, 60000, auto_ack));
    }
    refused!(c.future_subscribe(future.object_id, future.read_token, "sub", 0));
    refused!(c.future_ack_notification(future.object_id, 999));
    refused!(c.sync_dict_delta("test", "obj", 1, &[]));
    refused!(c.sync_counter_delta("test", "c", 1, &[]));
    refused!(svc.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Ring, "test", "obj")));

    let req = CreateOrOpenReq::named(ObjectKind::Dict, "test", "obj");
    let mut body = BinWriter::new();
    req.encode(&mut body);
    let grant = JobGrant::new(DataGrant {
        kid: 1,
        job_id: JobId::new(0, 1),
        incarnation: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        worker_id: 1,
        not_after_unix_ms: 10000,
        ephemeral_kinds: 0,
        audience: "data".into(),
        namespace: "test".into(),
        holder: "spiffe://test/worker".into(),
        entries: vec![DataGrantEntry::new(dict, ObjectKind::Dict as u8, 1)],
    });
    refused!(
        svc.dispatch_frame_for_caller(
            0,
            Caller::Job(&grant),
            Opcode::CreateOrOpenObject,
            0,
            1,
            body.into_vec(),
            &mut BinWriter::new()
        )
        .0
    );
    server.shutdown();
}

/// An observation and a nack on one dispatch thread use only their own confirmation flags.
#[test]
fn consecutive_frames_do_not_inherit_observations_or_effects() {
    let (log, server, _, q) = setup_server(ObjectKind::Queue, true, false);
    let svc = server.service();
    let missing = (q + 1).to_le_bytes().to_vec();
    let call = |op, body| svc.dispatch_frame(op, 0, 1, body, &mut BinWriter::new()).0;
    call(Opcode::DeleteObject, missing.clone()).unwrap();
    let mut nack = BinWriter::new();
    nack.write_u64(q);
    nack.write_u32(0);
    log.advance_at_barrier.store(true, Ordering::Release);
    call(Opcode::QueueNack, nack.into_vec()).unwrap();
    svc.recover_leadership().unwrap();
    log.advance_at_barrier.store(true, Ordering::Release);
    assert!(matches!(
        call(Opcode::DeleteObject, missing),
        Err(DataError::NotLeader { .. })
    ));
    server.shutdown();
}

/// An empty put can expire a waiting message so a failed final barrier leaves its outcome
/// unknown, whereas deleting a pending name whose CREATE never committed has no effect and
/// reports the barrier's refusal directly.
#[test]
fn a_failed_barrier_after_an_unlogged_queue_sweep_or_delete_reports_unknown() {
    let (log, server, mut c, q) = setup_server(ObjectKind::Queue, true, false);
    c.queue_put_batch_with_max_wait(q, &["expires"], 10, true)
        .unwrap();
    log.clock_ms.store(20, Ordering::Release);
    let mut body = BinWriter::new();
    body.write_u64(q);
    body.write_u64(0);
    body.write_u32(0);
    log.fail_barrier.store(true, Ordering::Release);
    log.release.store(true, Ordering::Release);
    assert!(matches!(
        join(prepared_frame(
            server.service().clone(),
            Opcode::QueuePut,
            body.into_vec()
        )),
        Err(DataError::Timeout(_))
    ));
    assert!(
        c.queue_get(q, "reader", 1, 0, 1000, false)
            .unwrap()
            .is_empty()
    );
    log.entered.store(false, Ordering::Release);
    log.release.store(false, Ordering::Release);
    let svc = server.service().clone();
    let creator = thread::Builder::new()
        .name("publishing-create".into())
        .spawn(move || {
            svc.create_or_open_internal(CreateOrOpenReq::named(
                ObjectKind::Queue,
                "test",
                "pending",
            ))
        })
        .unwrap();
    wait_for(&log.entered);
    // Give the deleting thread its own barrier signal while the publisher stays parked.
    log.entered.store(false, Ordering::Release);
    let delete = prepared_frame(
        server.service().clone(),
        Opcode::DeleteObject,
        (q + 1).to_le_bytes().to_vec(),
    );
    wait_for(&log.entered);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(delete), Err(DataError::NotLeader { .. })));
    assert_eq!(join(creator).unwrap().object_id, q + 1);
    assert_eq!(log.last_index(), 3);
    server.shutdown();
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

/// A forwarded mutation is proposed, applied, and answered by its home region. Skipping the
/// forwarding member's local barrier keeps the home region's answer (both `Ok` and a remote
/// error) when leadership is lost here, while a local unconfirmed mutation still requires the
/// local barrier.
#[test]
fn a_forwarded_add_keeps_its_answer_when_the_barrier_fails_here() {
    let home = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::new(DataService::in_memory()),
    )
    .unwrap()
    .with_reaper(false)
    .spawn();
    let mut at_home = client(&home);
    let (log, svc) = forwarding_member(&home);
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .unwrap()
        .with_reaper(false)
        .spawn();

    let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "test", "remote-counter");
    req.consistency = rvisor_infra_data::Consistency::Global;
    req.home_region = "local".into();
    req.max_val = Some(10);
    let counter = client(&server).create_or_open(&req).unwrap().object_id;
    let counter_at_home = at_home
        .open_object("test", "remote-counter", None)
        .unwrap()
        .object_id;

    log.fail_barrier.store(true, Ordering::Release);
    log.release.store(true, Ordering::Release);

    // 1. Forwarded mutation succeeds at home: home's Ok answer stands without running a local barrier.
    let mut add_ok = BinWriter::new();
    add_ok.write_u64(counter);
    add_ok.write_i64(5);
    let ok_answer = join(prepared_frame(
        server.service().clone(),
        Opcode::CounterAdd,
        add_ok.into_vec(),
    ));
    let ok_bytes = ok_answer.expect("forwarded CounterAdd must keep home's Ok answer");
    let mut r = BinReader::new(&ok_bytes);
    assert_eq!(r.read_i64().unwrap(), 5);
    r.finish().unwrap();
    assert!(
        !log.entered.load(Ordering::Acquire),
        "forwarded mutation must not run the forwarding member's local barrier"
    );
    assert_eq!(at_home.counter_get(counter_at_home, false).unwrap(), 5);

    // 2. Forwarded mutation returns a deterministic error from home: home's error stands.
    let mut add_oob = BinWriter::new();
    add_oob.write_u64(counter);
    add_oob.write_i64(20);
    let err_answer = join(prepared_frame(
        server.service().clone(),
        Opcode::CounterAdd,
        add_oob.into_vec(),
    ));
    assert!(
        matches!(
            err_answer,
            Err(DataError::BoundViolated {
                current_value: 5,
                ..
            })
        ),
        "{err_answer:?}"
    );
    assert!(
        !log.entered.load(Ordering::Acquire),
        "forwarded error must not run the forwarding member's local barrier"
    );
    assert_eq!(at_home.counter_get(counter_at_home, false).unwrap(), 5);

    // 3. A local (non-forwarded) unconfirmed mutation still runs the local barrier and is refused.
    let mut add_missing = BinWriter::new();
    add_missing.write_u64(u64::MAX);
    add_missing.write_i64(1);
    let local_answer = join(prepared_frame(
        server.service().clone(),
        Opcode::CounterAdd,
        add_missing.into_vec(),
    ));
    assert!(
        matches!(local_answer, Err(DataError::NotLeader { .. })),
        "{local_answer:?}"
    );
    assert!(
        log.entered.load(Ordering::Acquire),
        "local unconfirmed mutation must still run the local barrier"
    );

    server.shutdown();
    home.shutdown();
}

/// The same fetch on a ring this member holds: the cursor moved here, so the read is not
/// refused as if nothing had happened; its outcome is unknown.
#[test]
fn a_fetch_that_moved_its_cursor_is_not_refused_as_not_applied() {
    for payload in [
        vec![1],
        vec![1; rvisor_infra_data::DEFAULT_BLOB_SPILL_THRESHOLD + 1],
    ] {
        let (log, server, mut c, ring) = setup_server(ObjectKind::Ring, false, false);
        c.ring_append_batch(ring, &[payload.as_slice(), b"next"], true)
            .unwrap();
        c.ring_seek(ring, "r", 0).unwrap();
        let fetch = named_fetch(server.service().clone(), ring);
        wait_for(&log.entered);
        log.term.store(2, Ordering::Release);
        log.release.store(true, Ordering::Release);
        let answer = join(fetch);
        assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
        let next = c.ring_fetch(ring, "r", u64::MAX, 1, 1024, 0).unwrap();
        assert_eq!(next.items[0].payload, b"next");
        log.advance_at_barrier.store(true, Ordering::Release);
        let anonymous = c.ring_fetch(ring, "", 0, 1, 1024, 0);
        assert!(
            matches!(anonymous, Err(DataError::NotLeader { .. })),
            "{anonymous:?}"
        );
    }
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
    let mut opener = client(&server);
    let waits = server.service().durable_timing().gate_waits;
    let opening = thread::spawn(move || opener.create_or_open(&req));
    let until = Instant::now() + Duration::from_secs(2);
    while server.service().durable_timing().gate_waits == waits && Instant::now() < until {
        thread::sleep(Duration::from_millis(1));
    }
    let reached_gate =
        server.service().durable_timing().gate_waits == waits + 1 && !opening.is_finished();
    log.hold_receipt_unresolved.store(true, Ordering::Release);
    let mut reader = client(&server);
    let reading = thread::spawn(move || reader.open_object("test", "provisional", None));
    let mut lister = client(&server);
    let listing = thread::spawn(move || lister.list_objects("test", None));
    let until = Instant::now() + Duration::from_millis(300);
    while (!reading.is_finished() || !listing.is_finished()) && Instant::now() < until {
        thread::sleep(Duration::from_millis(1));
    }
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    let listed = join(listing);
    let created = join(creating);
    let opened = join(opening);
    let read = join(reading);
    assert!(matches!(created, Err(DataError::NotLeader { .. })));
    assert!(
        matches!(read, Err(DataError::Timeout(ref msg)) if msg == "an object's creation is still being logged"),
        "{read:?}"
    );
    assert!(
        matches!(&listed, Err(DataError::Timeout(msg)) if msg == "an object's creation is still being logged"),
        "{listed:?}"
    );
    assert!(
        c.list_objects("test", None)
            .unwrap()
            .iter()
            .all(|o| o.name != "provisional")
    );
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
    log.hold_receipt_unresolved.store(true, Ordering::Release);
    let pending = c.object_scan("test", None, "", None, 1);
    log.release.store(true, Ordering::Release);
    let published = join(creating).unwrap();
    let page = c.object_scan("test", None, "", None, 1).unwrap();
    let last = c
        .object_scan("test", None, "", Some(&page.cursor), 1)
        .unwrap();
    server.shutdown();
    assert!(
        matches!(&pending, Err(DataError::Timeout(msg)) if msg == "an object's creation is still being logged"),
        "{pending:?}"
    );
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].object_id, oid);
    assert_eq!(page.cursor, "obj");
    assert!(!page.done);
    assert_eq!(last.entries.len(), 1);
    assert_eq!(last.entries[0].object_id, published.object_id);
    assert_eq!(last.cursor, "zz");
    assert!(last.done);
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
    let first_retry = c.queue_ack(q, &[did], true);
    assert_eq!(log.last_index(), before);
    // The retry's own `Timeout` is not confirmed by a barrier; the actor's next round refuses
    // the parked removal.
    log.refuse_on_barrier.store(true, Ordering::Release);
    log.linearize_barrier().unwrap();
    assert!(log.ack_refused.load(Ordering::Acquire));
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

#[test]
fn a_direct_kind_mismatch_is_confirmed_before_it_is_returned() {
    let (log, server, mut c, oid) = setup_server(ObjectKind::Counter, false, false);
    let svc = server.service().clone();
    let open = thread::Builder::new()
        .name("prepared-read".into())
        .spawn(move || {
            svc.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Dict, "test", "obj"))
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    while !log.entered.load(Ordering::Acquire) && !open.is_finished() {
        assert!(Instant::now() < deadline, "open did not reach its barrier");
        thread::sleep(Duration::from_millis(1));
    }
    assert!(c.delete_object(oid).unwrap());
    log.term.store(2, Ordering::Release);
    log.release.store(true, Ordering::Release);
    let answer = join(open);
    assert!(
        matches!(answer, Err(DataError::NotLeader { .. })),
        "{answer:?}"
    );
}

#[test]
fn a_direct_open_after_dispatch_unwinds_requires_its_own_barrier() {
    let (log, server, _, _) = setup_server(ObjectKind::Counter, false, false);
    let svc = server.service().clone();
    log.panic_before_append.store(true, Ordering::Release);
    log.fail_barrier.store(true, Ordering::Release);
    log.release.store(true, Ordering::Release);
    let open = thread::Builder::new()
        .name("prepared-read".into())
        .spawn(move || {
            let mut body = BinWriter::new();
            CreateOrOpenReq::named(ObjectKind::Counter, "test", "new").encode(&mut body);
            let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                svc.dispatch_frame(
                    Opcode::CreateOrOpenObject,
                    0,
                    1,
                    body.into_vec(),
                    &mut BinWriter::new(),
                )
            }))
            .unwrap_err();
            assert_eq!(panic.downcast_ref::<&str>(), Some(&"pre-append panic"));
            svc.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, "test", "obj"))
        })
        .unwrap();
    let answer = join(open);
    assert!(
        matches!(answer, Err(DataError::NotLeader { .. })),
        "{answer:?}"
    );
    assert!(log.entered.load(Ordering::Acquire));
}

#[test]
fn a_seek_across_terms_reports_whether_it_stored_a_cursor() {
    for reader in ["", "r"] {
        let (log, _server, mut c, ring) = setup_server(ObjectKind::Ring, false, false);
        log.advance_at_barrier.store(true, Ordering::Release);
        let answer = c.ring_seek(ring, reader, 1);
        if reader.is_empty() {
            assert!(
                matches!(answer, Err(DataError::NotLeader { .. })),
                "{answer:?}"
            );
        } else {
            assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
            assert_eq!(
                c.ring_fetch(ring, reader, u64::MAX, 1, 1024, 0)
                    .unwrap()
                    .next_seq,
                1
            );
        }
    }
}

#[test]
fn a_named_fetch_that_lagged_before_storing_a_cursor_is_refused() {
    let (log, _server, mut c, _) = setup_server(ObjectKind::Ring, false, false);
    let mut req = CreateOrOpenReq::named(ObjectKind::Ring, "test", "short");
    req.capacity = 1;
    let ring = c.create_or_open(&req).unwrap().object_id;
    c.ring_append_batch(ring, &["a", "b"], true).unwrap();
    assert!(matches!(
        c.ring_fetch(ring, "r", 0, 1, 1024, 0),
        Err(DataError::RingLagged { .. })
    ));
    log.advance_at_barrier.store(true, Ordering::Release);
    let answer = c.ring_fetch(ring, "r", 0, 1, 1024, 0);
    assert!(
        matches!(answer, Err(DataError::NotLeader { .. })),
        "{answer:?}"
    );
    c.ring_stats(ring).unwrap(); // Sync the new term before the next admission.
    log.advance_at_barrier.store(true, Ordering::Release);
    let seek = c.ring_seek(ring, "r", 0);
    assert!(matches!(seek, Err(DataError::NotLeader { .. })), "{seek:?}");
}

#[test]
fn an_empty_fetch_only_stores_a_missing_named_cursor() {
    let (log, _server, mut c, ring) = setup_server(ObjectKind::Ring, false, false);
    log.advance_at_barrier.store(true, Ordering::Release);
    let first = c.ring_fetch(ring, "r", 7, 1, 1024, 0);
    assert!(matches!(first, Err(DataError::Timeout(_))), "{first:?}");
    assert_eq!(
        c.ring_fetch(ring, "r", u64::MAX, 1, 1024, 0)
            .unwrap()
            .next_seq,
        7
    );
    log.advance_at_barrier.store(true, Ordering::Release);
    let existing = c.ring_fetch(ring, "r", 8, 1, 1024, 0);
    assert!(
        matches!(existing, Err(DataError::NotLeader { .. })),
        "{existing:?}"
    );
}

fn stop_get_waiting_for_uncommitted_put(cancel: bool) {
    // A parked head is polled. A writer still waiting on its receipt needs an explicit wake.
    for parked in [true, false] {
        let (log, server, mut control, _) = setup_server(ObjectKind::Queue, false, false);
        let (sid, _) = control.open_session(60_000, "reader").unwrap();
        let id = control
            .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Queue, "poll", sid))
            .unwrap()
            .object_id;
        let mut writer = client(&server);
        log.hold_receipt_unresolved.store(parked, Ordering::Release);
        *log.next_action.lock().unwrap() = Action::HoldCommit;
        let put = thread::spawn(move || writer.queue_put_batch(id, &["pending"], true));
        let until = Instant::now() + Duration::from_secs(3);
        while !(put.is_finished() || log.entered.load(Ordering::Acquire)) && Instant::now() < until
        {
            thread::sleep(Duration::from_millis(1));
        }
        let svc = server.service().clone();
        let get = thread::Builder::new()
            .name("deadline-predecessor-wait".into())
            .spawn(move || {
                let mut request = BinWriter::new();
                request.write_u64(id);
                request.write_str("reader");
                request.write_u32(1);
                request.write_u32(20);
                request.write_u64(60_000);
                request.write_u8(1);
                let mut out = BinWriter::new();
                let answer = svc
                    .dispatch_frame(
                        Opcode::QueueGet,
                        rvisor_infra_data::FLAG_DURABLE,
                        95,
                        request.into_vec(),
                        &mut out,
                    )
                    .0;
                (answer, out.into_vec())
            })
            .unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while !log.second_entered.load(Ordering::Acquire) && Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
        let until = Instant::now() + Duration::from_millis(500);
        let stopped = if cancel {
            Ok(server.service().cancel_stream(95))
        } else {
            control.close_session(sid).map(|removed| removed == 1)
        };
        while !get.is_finished() && Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
        let prompt = get.is_finished() && Instant::now() < until;
        let pending = log.uncommitted.lock().unwrap().is_some();
        log.release.store(true, Ordering::Release);
        let put = join(put);
        let (answer, body) = join(get);
        assert!(
            log.second_entered.load(Ordering::Acquire),
            "get missed its deadline wait"
        );
        assert!(
            stopped.unwrap() && prompt && pending,
            "parked={parked}, prompt={prompt}, pending={pending}"
        );
        if parked {
            assert!(matches!(put, Err(DataError::Timeout(_))), "{put:?}");
        } else {
            put.unwrap();
        }
        if cancel {
            assert!(matches!(answer, Err(DataError::Cancelled(_))), "{answer:?}");
        } else {
            answer.unwrap();
            assert_eq!(body, 0u32.to_le_bytes());
        }
    }
}

#[test]
fn cancellation_wakes_the_get_waiting_for_an_uncommitted_put() {
    stop_get_waiting_for_uncommitted_put(true);
}

#[test]
fn close_wakes_the_get_waiting_for_an_uncommitted_put() {
    stop_get_waiting_for_uncommitted_put(false);
}

#[test]
fn session_close_retires_ephemeral_entry_for_prepared_write() {
    // Part of #2184:
    // (a) Request-path CloseSession retires the session's ephemeral entries so a writer holding
    //     an Arc<ObjectEntry> before close is refused NotFound and appends nothing after CLOSE.
    // (b) WAL replay of WAL_CMD_SESSION_CLOSE (remove_session_objects without request-path close)
    //     also retires the ephemeral entry atomically via retire_deleted().
    // (c) A refused CloseSession (NotLeader before append) leaves the session & object retryable.
    // (d) A timed-out CloseSession marks affected entries DeleteUnconfirmed (blocking a held
    //     writer with Timeout and appending nothing) while keeping CloseSession retryable.
    let (log, server, mut c, _) = setup(ObjectKind::Dict);

    // (a) Request-path close_session.
    let (sid_a, _) = c.open_session(60_000, "close-req").unwrap();
    let oid_a = c
        .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Dict, "test", sid_a))
        .unwrap()
        .object_id;
    let put_a = prepared_dict_put(&server, oid_a);
    wait_for(&log.entered);
    assert_eq!(c.close_session(sid_a).unwrap(), 1);
    let end_a = log.last_index();
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put_a), Err(DataError::NotFound(_))));
    assert_eq!(
        log.last_index(),
        end_a,
        "no write may be appended after request-path SESSION_CLOSE"
    );

    // (b) Replay-path WAL_CMD_SESSION_CLOSE (snapshot=false so settle_catalog does not resync).
    log.entered.store(false, Ordering::Release);
    log.release.store(false, Ordering::Release);
    let (sid_b, _) = c.open_session(60_000, "close-replay").unwrap();
    let oid_b = c
        .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Dict, "test", sid_b))
        .unwrap()
        .object_id;
    let put_b = prepared_dict_put(&server, oid_b);
    wait_for(&log.entered);
    let mut close_wal = BinWriter::with_capacity(16);
    close_wal.write_u8(23); // WAL_CMD_SESSION_CLOSE
    close_wal.write_u64(sid_b);
    let close_idx_b = log.append(close_wal.as_slice()).unwrap();
    assert_eq!(recover(&server), close_idx_b);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put_b), Err(DataError::NotFound(_))));
    assert_eq!(
        log.last_index(),
        close_idx_b,
        "no write may be appended after replayed SESSION_CLOSE"
    );

    // (c) Refused CloseSession (NotLeader before append) leaves session & object live/retryable.
    let (sid_c, _) = c.open_session(60_000, "close-refused").unwrap();
    let oid_c = c
        .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Dict, "test", sid_c))
        .unwrap()
        .object_id;
    log.fail_serial.store(true, Ordering::Release);
    assert!(matches!(
        c.close_session(sid_c),
        Err(DataError::NotLeader { .. })
    ));
    // Object is still writable and session is still closeable.
    c.dict_put(oid_c, &[("k", "v")], true).unwrap();
    assert_eq!(c.close_session(sid_c).unwrap(), 1);

    // (d) Timed-out CloseSession marks entries DeleteUnconfirmed, blocking a held writer while
    //     allowing CloseSession to be retried cleanly.
    log.entered.store(false, Ordering::Release);
    log.release.store(false, Ordering::Release);
    let (sid_d, _) = c.open_session(60_000, "close-timeout").unwrap();
    let oid_d = c
        .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Dict, "test", sid_d))
        .unwrap()
        .object_id;
    let put_d = prepared_dict_put(&server, oid_d);
    wait_for(&log.entered);
    log.timeout_serial.store(true, Ordering::Release);
    assert!(matches!(c.close_session(sid_d), Err(DataError::Timeout(_))));
    let end_d = log.last_index();
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put_d), Err(DataError::Timeout(_))));
    assert_eq!(
        log.last_index(),
        end_d,
        "no write may be appended after timed-out SESSION_CLOSE"
    );
    // Because `timeout_serial` appended WAL_CMD_SESSION_CLOSE before timing out, retrying
    // CloseSession resyncs from the log (applying the committed close and unlinking oid_d) and
    // returns 0 idempotently without appending a duplicate record.
    assert_eq!(c.close_session(sid_d).unwrap(), 0);
    assert_eq!(log.last_index(), end_d);
    assert!(matches!(
        c.dict_put(oid_d, &[("k", "v")], true),
        Err(DataError::NotFound(_))
    ));
}

#[test]
fn session_expiry_and_supersession_retire_ephemeral_entries() {
    // Part of #2184: both session expiry (tick_reaper) and fenced-session supersession
    // (request path and WAL replay path) retire unlinked ephemeral entries so a held
    // Arc<ObjectEntry> cannot write through them.
    let (log, server, mut c, _) = setup(ObjectKind::Dict);

    // (a) Session expiry via tick_reaper.
    let (sid_exp, _) = c.open_session(5_000, "expiring").unwrap();
    let oid_exp = c
        .create_or_open(&CreateOrOpenReq::ephemeral(
            ObjectKind::Dict,
            "test",
            sid_exp,
        ))
        .unwrap()
        .object_id;
    let put_exp = prepared_dict_put(&server, oid_exp);
    wait_for(&log.entered);
    log.clock_ms.fetch_add(10_000, Ordering::AcqRel);
    server.service().tick_reaper();
    let end_exp = log.last_index();
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put_exp), Err(DataError::NotFound(_))));
    assert_eq!(
        log.last_index(),
        end_exp,
        "no write may be appended after session expiry"
    );

    // (b) Request-path fenced-session supersession.
    log.entered.store(false, Ordering::Release);
    log.release.store(false, Ordering::Release);
    let job_a = JobId::new(1, 41);
    let (sid_f1, _) = c.session_open_fenced(60_000, job_a, 1, 1).unwrap();
    let oid_f1 = c
        .create_or_open(&CreateOrOpenReq::ephemeral(
            ObjectKind::Dict,
            "test",
            sid_f1,
        ))
        .unwrap()
        .object_id;
    let put_f1 = prepared_dict_put(&server, oid_f1);
    wait_for(&log.entered);
    let (_sid_f2, _) = c.session_open_fenced(60_000, job_a, 1, 2).unwrap();
    let end_f1 = log.last_index();
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put_f1), Err(DataError::NotFound(_))));
    assert_eq!(
        log.last_index(),
        end_f1,
        "no write may be appended after fenced-session supersession"
    );

    // (c) Replay-path fenced-session supersession (apply_session_open_fenced on WAL replay).
    log.entered.store(false, Ordering::Release);
    log.release.store(false, Ordering::Release);
    let job_b = JobId::new(1, 42);
    let (sid_r1, _) = c.session_open_fenced(60_000, job_b, 1, 1).unwrap();
    let oid_r1 = c
        .create_or_open(&CreateOrOpenReq::ephemeral(
            ObjectKind::Dict,
            "test",
            sid_r1,
        ))
        .unwrap()
        .object_id;
    let put_r1 = prepared_dict_put(&server, oid_r1);
    wait_for(&log.entered);
    let mut open_fenced_wal = BinWriter::with_capacity(64);
    open_fenced_wal.write_u8(24); // WAL_CMD_SESSION_OPEN_FENCED
    open_fenced_wal.write_u64(sid_r1 + 100);
    open_fenced_wal.write_u64(60_000);
    open_fenced_wal.write_u64(100_000);
    open_fenced_wal.write_u16(job_b.shard);
    open_fenced_wal.write_u64(job_b.sequence);
    open_fenced_wal.write_u64(1); // incarnation
    open_fenced_wal.write_u64(2); // epoch
    open_fenced_wal.write_u64(11_000);
    let superseded_idx = log.append(open_fenced_wal.as_slice()).unwrap();
    assert_eq!(recover(&server), superseded_idx);
    log.release.store(true, Ordering::Release);
    assert!(matches!(join(put_r1), Err(DataError::NotFound(_))));
    assert_eq!(
        log.last_index(),
        superseded_idx,
        "no write may be appended after replayed fenced-session supersession"
    );
}

#[test]
fn session_bound_create_racing_close_cannot_resurrect_object() {
    // Part of #2184:
    // (a) Request-side: session-bound CREATE paused right before its WAL_CMD_CREATE_OBJECT append
    //     is serialized with CloseSession so CLOSE commits after CREATE and removes the object
    //     both live and after forced snapshot recovery.
    // (b) Replay-side: WAL_CMD_CREATE_OBJECT for an already-closed session is rejected during
    //     replicated WAL replay and never resurrects the object on forced recovery.
    let (log, server, mut c, _) = setup_catalog(ObjectKind::Counter, true);

    // (a) Request-side race: pause CREATE at append_for_term while CloseSession arrives.
    let (sid_a, _) = c.open_session(60_000, "create-race").unwrap();
    log.hold_serial.store(true, Ordering::Release);
    let mut creator = client(&server);
    let create = thread::spawn(move || {
        creator.create_or_open(&CreateOrOpenReq::ephemeral(
            ObjectKind::Counter,
            "test",
            sid_a,
        ))
    });
    wait_for(&log.entered);

    let mut closer = client(&server);
    let close = thread::spawn(move || closer.close_session(sid_a));
    // CloseSession must wait for the in-flight session-bound CREATE rather than closing out from
    // under it and leaving a stray CREATE behind CLOSE.
    thread::sleep(Duration::from_millis(50));
    assert!(
        !close.is_finished(),
        "CloseSession must serialize behind an in-flight session-bound CREATE"
    );

    log.release.store(true, Ordering::Release);
    let oid_a = join(create).unwrap().object_id;
    assert_eq!(join(close).unwrap(), 1);
    assert!(matches!(
        c.counter_get(oid_a, false),
        Err(DataError::NotFound(_))
    ));
    // Forced snapshot/log recovery must NOT resurrect oid_a.
    recover(&server);
    assert!(matches!(
        c.counter_get(oid_a, false),
        Err(DataError::NotFound(_))
    ));

    // (b) Replay-side: WAL_CMD_CREATE_OBJECT after WAL_CMD_SESSION_CLOSE is rejected.
    log.allow_rejected_apply.store(true, Ordering::Release);
    let (sid_b, _) = c.open_session(60_000, "create-replay-orphan").unwrap();
    assert_eq!(c.close_session(sid_b).unwrap(), 0);
    let orphan_oid = 9_999u64;
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "test", sid_b);
    req.durable_default = true;
    req.home_region = DataServiceConfig::default().region_name;
    let mut create_wal = BinWriter::with_capacity(128);
    create_wal.write_u8(1); // WAL_CMD_CREATE_OBJECT
    create_wal.write_u64(orphan_oid);
    req.encode(&mut create_wal);
    create_wal.write_u128(0);
    create_wal.write_u128(0);
    log.append(create_wal.as_slice()).unwrap();

    recover(&server);
    assert!(
        matches!(
            c.counter_get(orphan_oid, false),
            Err(DataError::NotFound(_))
        ),
        "replayed WAL_CMD_CREATE_OBJECT for a closed session must not resurrect the object"
    );
}

#[test]
fn session_bound_lock_acquire_racing_close_cannot_grant_orphaned_lock() {
    // Part of #2184:
    // (a) Request-side: session-bound LockAcquire paused right before WAL_CMD_LOCK_GRANT append
    //     is serialized with CloseSession so CLOSE runs after GRANT and releases the lock both
    //     live and after forced snapshot recovery.
    // (b) Replay-side: WAL_CMD_LOCK_GRANT for an already-closed session is rejected during
    //     replicated WAL replay and never leaves an orphaned lock held live or after recovery.
    let (log, server, mut c, lock_oid) = setup_catalog(ObjectKind::Lock, true);

    // (a) Request-side race: pause LockAcquire at append_for_term while CloseSession arrives.
    let (sid_a, _) = c.open_session(60_000, "lock-race").unwrap();
    let holder_a = format!("session:{sid_a}:worker");
    log.hold_serial.store(true, Ordering::Release);
    let mut acquirer = client(&server);
    let holder_a_clone = holder_a.clone();
    let acquire = thread::spawn(move || {
        acquirer.lock_acquire(lock_oid, &holder_a_clone, LockMode::Exclusive, 60_000, 0)
    });
    wait_for(&log.entered);

    let mut closer = client(&server);
    let close = thread::spawn(move || closer.close_session(sid_a));
    thread::sleep(Duration::from_millis(50));
    assert!(
        !close.is_finished(),
        "CloseSession must serialize behind an in-flight session-bound LockAcquire"
    );

    log.release.store(true, Ordering::Release);
    let granted = join(acquire).unwrap();
    join(close).unwrap();
    assert!(
        c.lock_check(lock_oid, &holder_a, granted.fencing_token)
            .is_err(),
        "lock must be released live after serialized CloseSession"
    );
    recover(&server);
    assert!(
        c.lock_check(lock_oid, &holder_a, granted.fencing_token)
            .is_err(),
        "lock must remain released after forced snapshot recovery"
    );

    // (b) Replay-side: WAL_CMD_LOCK_GRANT after WAL_CMD_SESSION_CLOSE is rejected.
    log.allow_rejected_apply.store(true, Ordering::Release);
    let (sid_b, _) = c.open_session(60_000, "lock-replay-orphan").unwrap();
    assert_eq!(c.close_session(sid_b).unwrap(), 0);
    let holder_b = format!("session:{sid_b}:orphan");
    let mut grant_wal = BinWriter::with_capacity(64 + holder_b.len());
    grant_wal.write_u8(14); // WAL_CMD_LOCK_GRANT
    grant_wal.write_u64(lock_oid);
    grant_wal.write_str(&holder_b);
    grant_wal.write_u8(LockMode::Exclusive as u8);
    grant_wal.write_u64(60_000);
    grant_wal.write_u64(1_000);
    log.append(grant_wal.as_slice()).unwrap();

    recover(&server);
    // Expected next token if the orphaned grant had applied would be granted.fencing_token + 1.
    assert!(
        c.lock_check(lock_oid, &holder_b, granted.fencing_token + 1)
            .is_err(),
        "replayed WAL_CMD_LOCK_GRANT for a closed session must be rejected"
    );
    // Another holder can acquire the lock immediately with no contention.
    let fresh = c
        .lock_acquire(lock_oid, "fresh-holder", LockMode::Exclusive, 60_000, 0)
        .unwrap();
    assert!(
        c.lock_check(lock_oid, "fresh-holder", fresh.fencing_token)
            .is_ok()
    );
}

fn run_zero_wait_actor_refusal_schedule(with_sweep: bool) -> Result<(), DataError> {
    let (log, server, mut client, q) = setup_server(ObjectKind::Queue, false, false);
    if with_sweep {
        client
            .queue_put_batch_with_max_wait(q, &["ttl"], 10, true)
            .unwrap();
    }
    log.hold_receipt_unresolved.store(true, Ordering::Release);
    *log.next_action.lock().unwrap() = Action::HoldCommit;
    assert!(matches!(
        client.queue_put_batch(q, &["held"], true),
        Err(DataError::Timeout(_))
    ));
    let before = log.last_index();
    if with_sweep {
        log.clock_ms.store(20, Ordering::Release);
    }
    log.refuse_actor_read.store(true, Ordering::Release);
    let svc = server.service().clone();
    let answer = join(
        thread::Builder::new()
            .name("swept-zero-wait-actor".into())
            .spawn(move || {
                let mut req = BinWriter::new();
                req.write_u64(q);
                req.write_str("r");
                req.write_u32(1);
                req.write_u32(0);
                req.write_u64(60_000);
                req.write_u8(1);
                svc.dispatch_frame(
                    Opcode::QueueGet,
                    0,
                    1,
                    req.into_vec(),
                    &mut BinWriter::new(),
                )
                .0
            })
            .unwrap(),
    );
    log.clock_ms.store(0, Ordering::Release);
    let mut stats = BinWriter::new();
    server
        .service()
        .dispatch_frame(
            Opcode::QueueStats,
            FLAG_STALE_OK,
            2,
            q.to_le_bytes().to_vec(),
            &mut stats,
        )
        .0
        .unwrap();
    let bytes = stats.as_slice();
    let expired = u64::from_le_bytes(bytes[bytes.len() - 8..].try_into().unwrap());
    assert_eq!(expired, u64::from(with_sweep));
    assert_eq!(log.last_index(), before);
    answer
}

fn run_deadline_get_after_predecessor_schedule(
    with_sweep: bool,
    delete: bool,
) -> Result<(), DataError> {
    let (log, server, mut client, id) = setup_server(ObjectKind::Queue, false, false);
    if with_sweep {
        client
            .queue_put_batch_with_max_wait(id, &["expires"], 10, true)
            .unwrap();
    }
    *log.next_action.lock().unwrap() = Action::HoldReceipt;
    let put = thread::spawn(move || client.queue_put_batch(id, &["later"], true));
    wait_for(&log.entered);
    if with_sweep {
        log.clock_ms.store(20, Ordering::Release);
    }
    let svc = server.service().clone();
    let get = thread::Builder::new()
        .name("deadline-predecessor-wait".into())
        .spawn(move || {
            let mut req = BinWriter::new();
            req.write_u64(id);
            req.write_str("r");
            req.write_u32(1);
            req.write_u32(20);
            req.write_u64(60_000);
            req.write_u8(1);
            svc.dispatch_frame(
                Opcode::QueueGet,
                rvisor_infra_data::FLAG_DURABLE,
                95,
                req.into_vec(),
                &mut BinWriter::new(),
            )
            .0
        })
        .unwrap();
    wait_for(&log.second_entered);
    log.clock_ms.store(0, Ordering::Release);
    let mut stats = BinWriter::new();
    server
        .service()
        .dispatch_frame(
            Opcode::QueueStats,
            FLAG_STALE_OK,
            2,
            id.to_le_bytes().to_vec(),
            &mut stats,
        )
        .0
        .unwrap();
    let bytes = stats.as_slice();
    assert_eq!(u64::from_le_bytes(bytes[..8].try_into().unwrap()), 0);
    assert_eq!(
        u64::from_le_bytes(bytes[bytes.len() - 8..].try_into().unwrap()),
        u64::from(with_sweep)
    );
    let before = log.last_index();
    if delete {
        let svc = server.service().clone();
        let del = thread::Builder::new()
            .name("swept-get-delete".into())
            .spawn(move || {
                let mut out = BinWriter::new();
                svc.dispatch_frame(
                    Opcode::DeleteObject,
                    0,
                    2,
                    id.to_le_bytes().to_vec(),
                    &mut out,
                )
                .0
                .unwrap();
                assert_eq!(out.as_slice(), [1]);
            })
            .unwrap();
        wait_for(&log.dependent_entered);
        let gates = server.service().durable_timing().gate_waits;
        log.release.store(true, Ordering::Release);
        wait_for(&log.snapshot_taken);
        let until = Instant::now() + Duration::from_secs(5);
        while server.service().durable_timing().gate_waits == gates {
            assert!(Instant::now() < until);
            thread::yield_now();
        }
        log.release_snapshot.store(true, Ordering::Release);
        join(del);
    } else {
        *log.next_action.lock().unwrap() = Action::RefuseAndHoldReceipt;
        log.release.store(true, Ordering::Release);
    }
    join(put).unwrap();
    let answer = join(get);
    let added = log.last_index() - before;
    assert_eq!(added, u64::from(delete));
    if !delete {
        assert_eq!(log.leader_term().0, 1);
    }
    answer
}

#[test]
fn swept_zero_wait_get_reports_timeout_when_actor_read_refused() {
    let answer = run_zero_wait_actor_refusal_schedule(true);
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
}

#[test]
fn swept_deadline_get_reports_timeout_when_deleted_before_reselect() {
    let answer = run_deadline_get_after_predecessor_schedule(true, true);
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
}

#[test]
fn swept_deadline_get_reports_timeout_when_reselect_ack_refused() {
    let answer = run_deadline_get_after_predecessor_schedule(true, false);
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
}

#[test]
fn uneventful_get_preserves_refusal_when_no_message_was_swept() {
    let zero_wait = run_zero_wait_actor_refusal_schedule(false);
    assert!(
        matches!(zero_wait, Err(DataError::NotLeader { .. })),
        "zero-wait uneventful get should preserve NotLeader: {zero_wait:?}"
    );
    let deleted = run_deadline_get_after_predecessor_schedule(false, true);
    assert!(
        matches!(deleted, Err(DataError::NotFound(_))),
        "deadline uneventful get on deleted queue should preserve NotFound: {deleted:?}"
    );
    let ack_refused = run_deadline_get_after_predecessor_schedule(false, false);
    assert!(
        matches!(ack_refused, Err(DataError::NotLeader { .. })),
        "deadline uneventful get with refused ack should preserve NotLeader: {ack_refused:?}"
    );
}
