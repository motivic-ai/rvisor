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
    fn now_unix_ms(&self) -> u64 {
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

mod barriers_and_leases;
mod core_commit;
mod cursors_and_pins;
mod forwarding_and_catalog;
mod sessions_and_sweeps;
