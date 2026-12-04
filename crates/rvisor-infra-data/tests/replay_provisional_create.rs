#![forbid(unsafe_code)]

//! Regression tests for #2448: a WAL replay that runs while a losing creation's provisional
//! (unlogged) entry is still in the catalog must replace that provisional entry with the
//! winner's authoritative `WAL_CMD_CREATE_OBJECT` instead of skipping it.

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataError, DataLog, DataLogEntry, DataServer, DataServerHandle,
    DataService, DataServiceConfig, FLAG_STALE_OK, ListenEndpoint, ManualClock, ObjectKind,
};
use rvisor_protocol::LeaderTerm;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

struct SharedClusterLog {
    records: Mutex<Vec<DataLogEntry>>,
    term: AtomicU64,
    leader_id: AtomicU64,
}

impl SharedClusterLog {
    fn new(initial_leader: u64) -> Arc<Self> {
        Arc::new(Self {
            records: Mutex::new(Vec::new()),
            term: AtomicU64::new(1),
            leader_id: AtomicU64::new(initial_leader),
        })
    }

    fn failover_to(&self, new_leader: u64) -> u64 {
        self.leader_id.store(new_leader, Ordering::Release);
        self.term.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn append_raw(&self, payload: Vec<u8>) -> u64 {
        let mut records = self.records.lock().unwrap();
        let index = records.len() as u64 + 1;
        records.push(DataLogEntry {
            index,
            term: LeaderTerm(self.term.load(Ordering::Acquire)),
            payload,
        });
        index
    }

    fn record_at(&self, index: u64) -> DataLogEntry {
        self.records
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.index == index)
            .cloned()
            .expect("record at index")
    }
}

/// Snapshotless replicated `DataLog` view for a single member sharing [`SharedClusterLog`].
struct NodeLog {
    node_id: u64,
    shared: Arc<SharedClusterLog>,
    park_thread_name: Mutex<Option<&'static str>>,
    parked: AtomicBool,
    release: AtomicBool,
}

impl NodeLog {
    fn new(node_id: u64, shared: Arc<SharedClusterLog>) -> Arc<Self> {
        Arc::new(Self {
            node_id,
            shared,
            park_thread_name: Mutex::new(None),
            parked: AtomicBool::new(false),
            release: AtomicBool::new(false),
        })
    }

    fn arm_park_after_catalog_insert(&self, thread_name: &'static str) {
        self.parked.store(false, Ordering::Release);
        self.release.store(false, Ordering::Release);
        *self.park_thread_name.lock().unwrap() = Some(thread_name);
    }

    fn wait_parked(&self) {
        let until = Instant::now() + Duration::from_secs(8);
        while !self.parked.load(Ordering::Acquire) {
            assert!(Instant::now() < until, "timed out waiting for creator park");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn release_parked(&self) {
        self.release.store(true, Ordering::Release);
    }
}

impl DataLog for NodeLog {
    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        if !self.is_leader() {
            return Err(DataError::NotLeader {
                leader_addr: String::new(),
                msg: "not leader".into(),
            });
        }
        Ok(self.shared.append_raw(payload.to_vec()))
    }

    fn append_for_term(&self, payload: &[u8], term: LeaderTerm) -> Result<u64, DataError> {
        if !self.is_leader() || term != self.leader_term() {
            return Err(DataError::NotLeader {
                leader_addr: String::new(),
                msg: "stale term".into(),
            });
        }
        Ok(self.shared.append_raw(payload.to_vec()))
    }

    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        payloads.iter().map(|p| self.append(p)).collect()
    }

    fn replay_from(&self, from_index: u64) -> Result<Vec<DataLogEntry>, DataError> {
        Ok(self
            .shared
            .records
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.index >= from_index)
            .cloned()
            .collect())
    }

    fn last_index(&self) -> u64 {
        self.shared.records.lock().unwrap().len() as u64
    }

    fn leader_term(&self) -> LeaderTerm {
        LeaderTerm(self.shared.term.load(Ordering::Acquire))
    }

    fn advance_leader_term(&self, term: LeaderTerm) -> Result<LeaderTerm, DataError> {
        self.shared.term.fetch_max(term.0, Ordering::AcqRel);
        Ok(self.leader_term())
    }

    fn is_replicated(&self) -> bool {
        // In `create_or_open_internal`, `is_replicated()` is checked twice at admission and a
        // third time immediately after inserting the provisional entry into the catalog, right
        // before acquiring `durable_gate` and calling `ensure_object_logged`.
        thread_local! {
            static CALLS: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
        }
        let target = *self.park_thread_name.lock().unwrap();
        if let Some(name) = target
            && thread::current().name() == Some(name)
        {
            let n = CALLS.get() + 1;
            CALLS.set(n);
            if n == 3 {
                self.parked.store(true, Ordering::Release);
                let until = Instant::now() + Duration::from_secs(8);
                while !self.release.load(Ordering::Acquire) && Instant::now() < until {
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }
        true
    }

    fn is_leader(&self) -> bool {
        self.shared.leader_id.load(Ordering::Acquire) == self.node_id
    }

    fn linearize_barrier(&self) -> Result<u64, DataError> {
        if !self.is_leader() {
            return Err(DataError::NotLeader {
                leader_addr: String::new(),
                msg: "not leader".into(),
            });
        }
        Ok(self.last_index())
    }

    fn has_state_snapshot(&self) -> bool {
        false
    }

    fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, DataError> {
        Ok(None)
    }

    fn compact_up_to(&self, _up_to_index: u64) -> Result<(), DataError> {
        Ok(())
    }

    fn flush(&self) -> Result<(), DataError> {
        Ok(())
    }
}

fn spawn_member(log: Arc<NodeLog>, clock: Arc<ManualClock>) -> DataServerHandle {
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            log,
            Arc::new(MemoryStore::new()),
            clock,
        )
        .unwrap(),
    );
    DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .unwrap()
        .with_reaper(false)
        .spawn()
}

fn connect(server: &DataServerHandle) -> DataClient {
    let c = DataClient::connect_str(&server.bound_addr().to_string()).unwrap();
    let timeout = Some(Duration::from_secs(8));
    c.set_timeouts(timeout, timeout).unwrap();
    c
}

fn join_timeout<T>(handle: thread::JoinHandle<T>) -> T {
    let until = Instant::now() + Duration::from_secs(10);
    while !handle.is_finished() {
        assert!(Instant::now() < until, "spawned thread did not finish");
        thread::sleep(Duration::from_millis(1));
    }
    handle.join().unwrap()
}

/// Exact reviewer schedule from #2448:
/// - Losing named Dict publisher inserts a provisional entry at id=2 on the old leader and pauses.
/// - New leader commits a different named Counter at id=2 and adds +7.
/// - Old leader (snapshotless) replays via a stale-allowed read BEFORE the losing publisher rolls
///   back.
/// - Both before and after the losing publisher rolls back (and after leadership returns to the
///   old leader), the winning Counter at id=2 and its name remain intact and the losing Dict name
///   is absent.
#[test]
fn replay_overwrites_provisional_named_dict_with_winning_counter() {
    let shared = SharedClusterLog::new(1);
    let clock = Arc::new(ManualClock::new(1_000));
    let old_log = NodeLog::new(1, shared.clone());
    let new_log = NodeLog::new(2, shared.clone());
    let old_server = spawn_member(old_log.clone(), clock.clone());
    let new_server = spawn_member(new_log.clone(), clock);

    let mut old_client = connect(&old_server);
    let mut new_client = connect(&new_server);

    // Seed object id=1 so the racing creates both allocate id=2.
    let seed = old_client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "app", "seed"))
        .unwrap();
    assert_eq!(seed.object_id, 1);
    new_server.service().sync_from_log().unwrap();

    // Pause a losing named Dict creation right after provisional catalog insert at id=2.
    old_log.arm_park_after_catalog_insert("losing-dict-create");
    let old_svc = old_server.service().clone();
    let loser = thread::Builder::new()
        .name("losing-dict-create".into())
        .spawn(move || {
            old_svc.create_or_open_internal(CreateOrOpenReq::named(
                ObjectKind::Dict,
                "app",
                "losing-dict",
            ))
        })
        .unwrap();
    old_log.wait_parked();

    // Fail over to the new leader and commit the winning Counter at id=2 with value 7.
    shared.failover_to(2);
    let win = new_client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "app",
            "winning-counter",
        ))
        .unwrap();
    assert_eq!(win.object_id, 2);
    assert_eq!(new_client.counter_add(2, 7, true).unwrap(), 7);

    // Before the losing Dict publisher rolls back, force replay on the old leader via a
    // stale-allowed read.
    assert_eq!(old_client.counter_get(2, true).unwrap(), 7);
    let opened_before = old_client
        .open_object_with_flags(
            "app",
            "winning-counter",
            Some(ObjectKind::Counter),
            FLAG_STALE_OK,
        )
        .unwrap();
    assert_eq!(opened_before.object_id, 2);
    assert!(matches!(
        old_client.open_object_with_flags("app", "losing-dict", None, FLAG_STALE_OK),
        Err(DataError::NotFound(_))
    ));

    // Release the losing Dict publisher so it fails and runs its rollback path.
    old_log.release_parked();
    let loser_res = join_timeout(loser);
    assert!(
        matches!(loser_res, Err(DataError::NotLeader { .. })),
        "expected losing creator to fail with NotLeader, got {loser_res:?}"
    );

    // After rollback, the winning Counter must still be intact and the losing Dict absent.
    assert_eq!(old_client.counter_get(2, true).unwrap(), 7);
    let opened_after = old_client
        .open_object_with_flags(
            "app",
            "winning-counter",
            Some(ObjectKind::Counter),
            FLAG_STALE_OK,
        )
        .unwrap();
    assert_eq!(opened_after.object_id, 2);
    assert!(matches!(
        old_client.open_object_with_flags("app", "losing-dict", None, FLAG_STALE_OK),
        Err(DataError::NotFound(_))
    ));

    // Return leadership to the old leader and verify full leader reads/opens see the winner.
    shared.failover_to(1);
    assert_eq!(old_client.counter_get(2, false).unwrap(), 7);
    let reopened = old_client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "app",
            "winning-counter",
        ))
        .unwrap();
    assert_eq!(reopened.object_id, 2);
    assert!(!reopened.created);
    assert!(matches!(
        old_client.open_object("app", "losing-dict", None),
        Err(DataError::NotFound(_))
    ));

    old_server.shutdown();
    new_server.shutdown();
}

/// Ephemeral session-bound provisional entry evicted by replay:
/// - Subcase 1: winner belongs to a DIFFERENT session (S2 != S1). Closing S1 must NOT delete the
///   winner; closing S2 must delete it.
/// - Subcase 2: winner belongs to the SAME session (S1 == S1). Replay must NOT detach the winner
///   from S1, and losing rollback must NOT detach it either; closing S1 must delete it.
#[test]
fn replay_overwrites_provisional_ephemeral_session_object_same_and_different_session() {
    // --- Subcase 1: different sessions (S1 vs S2) ---
    {
        let shared = SharedClusterLog::new(1);
        let clock = Arc::new(ManualClock::new(1_000));
        let old_log = NodeLog::new(1, shared.clone());
        let new_log = NodeLog::new(2, shared.clone());
        let old_server = spawn_member(old_log.clone(), clock.clone());
        let new_server = spawn_member(new_log.clone(), clock);

        let mut old_client = connect(&old_server);
        let mut new_client = connect(&new_server);

        let (s1, _) = old_client.open_session(60_000, "s1").unwrap();
        let (s2, _) = old_client.open_session(60_000, "s2").unwrap();
        let seed = old_client
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "app", "seed"))
            .unwrap();
        assert_eq!(seed.object_id, 1);
        new_server.service().sync_from_log().unwrap();

        old_log.arm_park_after_catalog_insert("losing-eph-diff");
        let old_svc = old_server.service().clone();
        let loser = thread::Builder::new()
            .name("losing-eph-diff".into())
            .spawn(move || {
                old_svc.create_or_open_internal(CreateOrOpenReq::ephemeral(
                    ObjectKind::Dict,
                    "app",
                    s1,
                ))
            })
            .unwrap();
        old_log.wait_parked();

        shared.failover_to(2);
        let win = new_client
            .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Counter, "app", s2))
            .unwrap();
        assert_eq!(win.object_id, 2);
        assert_eq!(new_client.counter_add(2, 11, true).unwrap(), 11);

        // Replay while provisional S1 entry is still in catalog.
        assert_eq!(old_client.counter_get(2, true).unwrap(), 11);

        // Release losing S1 creator; rollback must not touch the S2 winner.
        old_log.release_parked();
        assert!(matches!(
            join_timeout(loser),
            Err(DataError::NotLeader { .. })
        ));

        shared.failover_to(1);
        assert_eq!(old_client.counter_get(2, false).unwrap(), 11);

        // Closing S1 must NOT delete object 2 (it was detached from S1 and belongs to S2).
        old_client.close_session(s1).unwrap();
        assert_eq!(old_client.counter_get(2, false).unwrap(), 11);

        // Closing S2 must delete object 2.
        old_client.close_session(s2).unwrap();
        assert!(matches!(
            old_client.counter_get(2, false),
            Err(DataError::NotFound(_))
        ));

        old_server.shutdown();
        new_server.shutdown();
    }

    // --- Subcase 2: same session (S1 == S1) ---
    {
        let shared = SharedClusterLog::new(1);
        let clock = Arc::new(ManualClock::new(1_000));
        let old_log = NodeLog::new(1, shared.clone());
        let new_log = NodeLog::new(2, shared.clone());
        let old_server = spawn_member(old_log.clone(), clock.clone());
        let new_server = spawn_member(new_log.clone(), clock);

        let mut old_client = connect(&old_server);
        let mut new_client = connect(&new_server);

        let (s1, _) = old_client.open_session(60_000, "s1").unwrap();
        let seed = old_client
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "app", "seed"))
            .unwrap();
        assert_eq!(seed.object_id, 1);
        new_server.service().sync_from_log().unwrap();

        old_log.arm_park_after_catalog_insert("losing-eph-same");
        let old_svc = old_server.service().clone();
        let loser = thread::Builder::new()
            .name("losing-eph-same".into())
            .spawn(move || {
                old_svc.create_or_open_internal(CreateOrOpenReq::ephemeral(
                    ObjectKind::Dict,
                    "app",
                    s1,
                ))
            })
            .unwrap();
        old_log.wait_parked();

        shared.failover_to(2);
        let win = new_client
            .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Counter, "app", s1))
            .unwrap();
        assert_eq!(win.object_id, 2);
        assert_eq!(new_client.counter_add(2, 19, true).unwrap(), 19);

        // Replay while provisional S1 entry is still in catalog.
        assert_eq!(old_client.counter_get(2, true).unwrap(), 19);

        // Release losing S1 creator; rollback must NOT detach the winner from S1.
        old_log.release_parked();
        assert!(matches!(
            join_timeout(loser),
            Err(DataError::NotLeader { .. })
        ));

        shared.failover_to(1);
        assert_eq!(old_client.counter_get(2, false).unwrap(), 19);

        // Closing S1 MUST delete object 2, proving it remained attached to S1.
        old_client.close_session(s1).unwrap();
        assert!(matches!(
            old_client.counter_get(2, false),
            Err(DataError::NotFound(_))
        ));

        old_server.shutdown();
        new_server.shutdown();
    }
}

/// Different-kind conflict in the same replay batch: provisional Queue at id=2 vs winning Dict at
/// id=2 followed immediately by `DictPut` in the same replay batch.
#[test]
fn replay_overwrites_provisional_queue_with_winning_dict_and_put_in_same_batch() {
    let shared = SharedClusterLog::new(1);
    let clock = Arc::new(ManualClock::new(1_000));
    let old_log = NodeLog::new(1, shared.clone());
    let new_log = NodeLog::new(2, shared.clone());
    let old_server = spawn_member(old_log.clone(), clock.clone());
    let new_server = spawn_member(new_log.clone(), clock);

    let mut old_client = connect(&old_server);
    let mut new_client = connect(&new_server);

    let seed = old_client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "app", "seed"))
        .unwrap();
    assert_eq!(seed.object_id, 1);
    new_server.service().sync_from_log().unwrap();

    old_log.arm_park_after_catalog_insert("losing-queue-create");
    let old_svc = old_server.service().clone();
    let loser = thread::Builder::new()
        .name("losing-queue-create".into())
        .spawn(move || {
            old_svc.create_or_open_internal(CreateOrOpenReq::named(
                ObjectKind::Queue,
                "app",
                "losing-queue",
            ))
        })
        .unwrap();
    old_log.wait_parked();

    shared.failover_to(2);
    let win = new_client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "app",
            "winning-dict",
        ))
        .unwrap();
    assert_eq!(win.object_id, 2);
    new_client
        .dict_put(2, &[(b"alpha".as_slice(), b"beta".as_slice())], true)
        .unwrap();

    // Single replay batch contains CREATE(id=2, Dict) + DICT_PUT(id=2, "alpha" -> "beta").
    let got = old_client
        .dict_get(2, &[b"alpha".as_slice()], true)
        .unwrap();
    assert_eq!(
        got[0].as_ref().map(|item| item.value.as_slice()),
        Some(b"beta".as_slice())
    );

    // Release losing Queue creator; rollback must leave the Dict intact.
    old_log.release_parked();
    assert!(matches!(
        join_timeout(loser),
        Err(DataError::NotLeader { .. })
    ));

    shared.failover_to(1);
    let got_after = old_client
        .dict_get(2, &[b"alpha".as_slice()], false)
        .unwrap();
    assert_eq!(
        got_after[0].as_ref().map(|item| item.value.as_slice()),
        Some(b"beta".as_slice())
    );
    let reopened = old_client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "app",
            "winning-dict",
        ))
        .unwrap();
    assert_eq!(reopened.object_id, 2);
    assert!(!reopened.created);
    assert!(matches!(
        old_client.open_object("app", "losing-queue", None),
        Err(DataError::NotFound(_))
    ));

    old_server.shutdown();
    new_server.shutdown();
}

/// Idempotent replay: replaying a `WAL_CMD_CREATE_OBJECT` for an already-logged authoritative
/// Counter must NOT replace the entry or lose its accumulated value.
#[test]
fn replay_preserves_already_logged_authoritative_entry() {
    let shared = SharedClusterLog::new(1);
    let clock = Arc::new(ManualClock::new(1_000));
    let log = NodeLog::new(1, shared.clone());
    let server = spawn_member(log, clock);

    let mut client = connect(&server);
    let created = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "app", "cnt"))
        .unwrap();
    assert_eq!(created.object_id, 1);
    let create_entry = shared.record_at(1);
    assert_eq!(client.counter_add(1, 42, true).unwrap(), 42);

    // Append a duplicate WAL_CMD_CREATE_OBJECT for id=1 at a higher log index and replay it.
    shared.append_raw(create_entry.payload);
    server.service().sync_from_log().unwrap();

    assert_eq!(client.counter_get(1, false).unwrap(), 42);
    server.shutdown();
}
