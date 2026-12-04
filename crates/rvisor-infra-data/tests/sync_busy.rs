#![forbid(unsafe_code)]

//! Integration tests for issue #2499: a logged `SyncCounterDelta` or `SyncDictDelta` (and an
//! empty replicated `SyncCounterDelta`) whose target object is busy with an in-flight or parked
//! durable write must answer `TxConflict` immediately instead of blocking on `durable_gate` or
//! `pending_applies`. The regional sender keeps the peer `Healthy` (or `Recovering` without
//! premature promotion), continues syncing unrelated objects without stalling, preserves the busy
//! object's dirty generation, and converges once the busy write clears.

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BatchEnqueueError, Consistency, CreateOrOpenReq, DataClient, DataError, DataLog, DataLogEntry,
    DataRaftStateMachine, DataServer, DataServerHandle, DataService, DataServiceConfig,
    DurabilityMode, ListenEndpoint, LocalWalDataLog, ManualClock, ObjectKind, RaftDataLog,
    RegionHealth, SystemClock, UnresolvedSync,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};
use rvisor_protocol::LeaderTerm;

const SLOW_DISK_CHECK_QUORUM_MS: u64 = 5_000;
const ELECTION_TIMEOUT_MIN_MS: u64 = 400;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-data-sync-busy-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn connect_client(addr: &str) -> DataClient {
    let c = DataClient::connect_str(addr).expect("connect DataClient");
    c.set_timeouts(Some(Duration::from_secs(10)), Some(Duration::from_secs(10)))
        .expect("set DataClient timeouts");
    c
}

fn wait_until<F>(timeout: Duration, desc: &str, mut pred: F)
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("timed out after {timeout:?} waiting for: {desc}");
}

/// `DataLog` wrapper that can deterministically either:
/// - hold a single `append` or `wait_synced_index` call in flight (keeping `durable_gate` held for
///   serial writes like `CounterSet` / `DictClear`), or
/// - park a single pipelined `wait_synced_index` call in `pending_applies` with `durable_gate`
///   released, holding its unresolved outcome as `Pending` until released.
struct ControllableLog<L: DataLog> {
    inner: L,
    hold_append: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    hold_wait_synced: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    park_next_wait: AtomicBool,
    hold_parked: AtomicBool,
    parked_tokens: Mutex<HashMap<u64, u64>>,
}

impl<L: DataLog> ControllableLog<L> {
    fn new(inner: L) -> Self {
        Self {
            inner,
            hold_append: Mutex::new(None),
            hold_wait_synced: Mutex::new(None),
            park_next_wait: AtomicBool::new(false),
            hold_parked: AtomicBool::new(false),
            parked_tokens: Mutex::new(HashMap::new()),
        }
    }

    fn arm_hold_append(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *self.hold_append.lock().unwrap() = Some((entered_tx, release_rx));
        (entered_rx, release_tx)
    }

    fn arm_hold_wait_synced(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *self.hold_wait_synced.lock().unwrap() = Some((entered_tx, release_rx));
        (entered_rx, release_tx)
    }

    fn arm_park_next_wait(&self) {
        self.hold_parked.store(true, Ordering::Release);
        self.park_next_wait.store(true, Ordering::Release);
    }

    fn release_parked(&self) {
        self.hold_parked.store(false, Ordering::Release);
    }
}

impl<L: DataLog> DataLog for ControllableLog<L> {
    fn check_state(&self) -> Result<(), DataError> {
        self.inner.check_state()
    }

    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        let hold = self.hold_append.lock().unwrap().take();
        if let Some((entered, release)) = hold {
            let _ = entered.send(());
            let _ = release.recv_timeout(Duration::from_secs(15));
        }
        self.inner.append(payload)
    }

    fn proposal_timeout(&self) -> Duration {
        self.inner.proposal_timeout()
    }

    fn actor_read_index(&self) -> Result<u64, DataError> {
        self.inner.actor_read_index()
    }

    fn refusal_generation(&self) -> u64 {
        self.inner.refusal_generation()
    }

    fn append_for_term(&self, payload: &[u8], term: LeaderTerm) -> Result<u64, DataError> {
        self.inner.append_for_term(payload, term)
    }

    fn append_enqueue(&self, payload: &[u8]) -> Result<(u64, u64), DataError> {
        self.inner.append_enqueue(payload)
    }

    fn append_enqueue_for_term(
        &self,
        payload: &[u8],
        expected_term: Option<LeaderTerm>,
        unless_refused_since: Option<u64>,
    ) -> Result<(u64, u64), DataError> {
        self.inner
            .append_enqueue_for_term(payload, expected_term, unless_refused_since)
    }

    fn append_enqueue_prefixed(
        &self,
        prefix: &[u8],
        payload: &[u8],
    ) -> Result<(u64, u64), DataError> {
        self.inner.append_enqueue_prefixed(prefix, payload)
    }

    fn append_enqueue_prefixed_for_term(
        &self,
        prefix: &[u8],
        payload: &[u8],
        expected_term: Option<LeaderTerm>,
        unless_refused_since: Option<u64>,
    ) -> Result<(u64, u64), DataError> {
        self.inner.append_enqueue_prefixed_for_term(
            prefix,
            payload,
            expected_term,
            unless_refused_since,
        )
    }

    fn append_batch_enqueue(
        &self,
        payloads: &[Vec<u8>],
    ) -> Result<(Vec<u64>, u64), BatchEnqueueError> {
        self.inner.append_batch_enqueue(payloads)
    }

    fn append_batch_enqueue_for_term(
        &self,
        payloads: &[Vec<u8>],
        expected_term: Option<LeaderTerm>,
        unless_refused_since: Option<u64>,
    ) -> Result<(Vec<u64>, u64), BatchEnqueueError> {
        self.inner
            .append_batch_enqueue_for_term(payloads, expected_term, unless_refused_since)
    }

    fn wait_synced(&self, sync_token: u64) -> Result<(), DataError> {
        self.wait_synced_index(sync_token)?;
        Ok(())
    }

    fn wait_synced_index(&self, sync_token: u64) -> Result<u64, DataError> {
        let hold = self.hold_wait_synced.lock().unwrap().take();
        if let Some((entered, release)) = hold {
            let _ = entered.send(());
            let _ = release.recv_timeout(Duration::from_secs(15));
        }
        let idx = self.inner.wait_synced_index(sync_token)?;
        if sync_token != 0 && self.park_next_wait.swap(false, Ordering::AcqRel) {
            self.parked_tokens.lock().unwrap().insert(sync_token, idx);
            return Err(DataError::Timeout("forced park for sync_busy test".into()));
        }
        Ok(idx)
    }

    fn is_unresolved(&self, sync_token: u64) -> bool {
        self.parked_tokens.lock().unwrap().contains_key(&sync_token)
            || self.inner.is_unresolved(sync_token)
    }

    fn poll_unresolved(&self, sync_token: u64) -> UnresolvedSync {
        let mut parked = self.parked_tokens.lock().unwrap();
        if let Some(&idx) = parked.get(&sync_token) {
            if self.hold_parked.load(Ordering::Acquire) {
                return UnresolvedSync::Pending;
            }
            parked.remove(&sync_token);
            return UnresolvedSync::Committed(idx);
        }
        drop(parked);
        self.inner.poll_unresolved(sync_token)
    }

    fn forget_unresolved(&self, sync_token: u64) {
        self.parked_tokens.lock().unwrap().remove(&sync_token);
        self.inner.forget_unresolved(sync_token);
    }

    fn synced_token(&self) -> Option<u64> {
        self.inner.synced_token()
    }

    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        self.inner.append_batch(payloads)
    }

    fn replay_from(&self, from_index: u64) -> Result<Vec<DataLogEntry>, DataError> {
        self.inner.replay_from(from_index)
    }

    fn leader_term(&self) -> LeaderTerm {
        self.inner.leader_term()
    }

    fn advance_leader_term(&self, min_term: LeaderTerm) -> Result<LeaderTerm, DataError> {
        self.inner.advance_leader_term(min_term)
    }

    fn last_index(&self) -> u64 {
        self.inner.last_index()
    }

    fn compact_up_to(&self, index: u64) -> Result<(), DataError> {
        self.inner.compact_up_to(index)
    }

    fn flush(&self) -> Result<(), DataError> {
        self.inner.flush()
    }

    fn is_replicated(&self) -> bool {
        self.inner.is_replicated()
    }

    fn is_leader(&self) -> bool {
        self.inner.is_leader()
    }

    fn linearize_barrier(&self) -> Result<u64, DataError> {
        self.inner.linearize_barrier()
    }
}

/// Thin wrapper so `Arc<RaftDataLog<...>>` can be wrapped in `ControllableLog`.
struct SharedRaftLog(Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>);

impl DataLog for SharedRaftLog {
    fn check_state(&self) -> Result<(), DataError> {
        self.0.check_state()
    }
    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        self.0.append(payload)
    }
    fn proposal_timeout(&self) -> Duration {
        self.0.proposal_timeout()
    }
    fn actor_read_index(&self) -> Result<u64, DataError> {
        self.0.actor_read_index()
    }
    fn refusal_generation(&self) -> u64 {
        self.0.refusal_generation()
    }
    fn append_for_term(&self, payload: &[u8], term: LeaderTerm) -> Result<u64, DataError> {
        self.0.append_for_term(payload, term)
    }
    fn append_enqueue(&self, payload: &[u8]) -> Result<(u64, u64), DataError> {
        self.0.append_enqueue(payload)
    }
    fn append_enqueue_for_term(
        &self,
        payload: &[u8],
        expected_term: Option<LeaderTerm>,
        unless_refused_since: Option<u64>,
    ) -> Result<(u64, u64), DataError> {
        self.0
            .append_enqueue_for_term(payload, expected_term, unless_refused_since)
    }
    fn append_enqueue_prefixed(
        &self,
        prefix: &[u8],
        payload: &[u8],
    ) -> Result<(u64, u64), DataError> {
        self.0.append_enqueue_prefixed(prefix, payload)
    }
    fn append_enqueue_prefixed_for_term(
        &self,
        prefix: &[u8],
        payload: &[u8],
        expected_term: Option<LeaderTerm>,
        unless_refused_since: Option<u64>,
    ) -> Result<(u64, u64), DataError> {
        self.0.append_enqueue_prefixed_for_term(
            prefix,
            payload,
            expected_term,
            unless_refused_since,
        )
    }
    fn append_batch_enqueue(
        &self,
        payloads: &[Vec<u8>],
    ) -> Result<(Vec<u64>, u64), BatchEnqueueError> {
        self.0.append_batch_enqueue(payloads)
    }
    fn append_batch_enqueue_for_term(
        &self,
        payloads: &[Vec<u8>],
        expected_term: Option<LeaderTerm>,
        unless_refused_since: Option<u64>,
    ) -> Result<(Vec<u64>, u64), BatchEnqueueError> {
        self.0
            .append_batch_enqueue_for_term(payloads, expected_term, unless_refused_since)
    }
    fn wait_synced(&self, sync_token: u64) -> Result<(), DataError> {
        self.0.wait_synced(sync_token)
    }
    fn wait_synced_index(&self, sync_token: u64) -> Result<u64, DataError> {
        self.0.wait_synced_index(sync_token)
    }
    fn is_unresolved(&self, sync_token: u64) -> bool {
        self.0.is_unresolved(sync_token)
    }
    fn poll_unresolved(&self, sync_token: u64) -> UnresolvedSync {
        self.0.poll_unresolved(sync_token)
    }
    fn forget_unresolved(&self, sync_token: u64) {
        self.0.forget_unresolved(sync_token);
    }
    fn synced_token(&self) -> Option<u64> {
        self.0.synced_token()
    }
    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        self.0.append_batch(payloads)
    }
    fn replay_from(&self, from_index: u64) -> Result<Vec<DataLogEntry>, DataError> {
        self.0.replay_from(from_index)
    }
    fn leader_term(&self) -> LeaderTerm {
        self.0.leader_term()
    }
    fn advance_leader_term(&self, min_term: LeaderTerm) -> Result<LeaderTerm, DataError> {
        self.0.advance_leader_term(min_term)
    }
    fn last_index(&self) -> u64 {
        self.0.last_index()
    }
    fn compact_up_to(&self, index: u64) -> Result<(), DataError> {
        self.0.compact_up_to(index)
    }
    fn flush(&self) -> Result<(), DataError> {
        self.0.flush()
    }
    fn is_replicated(&self) -> bool {
        self.0.is_replicated()
    }
    fn is_leader(&self) -> bool {
        self.0.is_leader()
    }
    fn linearize_barrier(&self) -> Result<u64, DataError> {
        self.0.linearize_barrier()
    }
}

struct LocalNode {
    svc: Arc<DataService>,
    server: Option<DataServerHandle>,
    addr: String,
    _dir: TempDirGuard,
}

impl Drop for LocalNode {
    fn drop(&mut self) {
        if let Some(srv) = self.server.take() {
            srv.shutdown();
        }
    }
}

fn spawn_local_receiver(label: &str) -> (LocalNode, Arc<ControllableLog<LocalWalDataLog>>) {
    let dir = TempDirGuard::new(label);
    let wal = LocalWalDataLog::open(
        dir.path().join("wal.log"),
        DurabilityMode::WalFdatasyncGroupCommit,
    )
    .expect("open local WAL");
    let log = Arc::new(ControllableLog::new(wal));
    let cfg = DataServiceConfig {
        region_name: "us-west".into(),
        region_id: 2,
        ..DataServiceConfig::default()
    };
    let svc = Arc::new(
        DataService::open(
            cfg,
            Arc::clone(&log) as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open receiver DataService"),
    );
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind receiver DataServer")
        .with_reaper(false)
        .spawn();
    let addr = server.bound_addr().to_string();
    (
        LocalNode {
            svc,
            server: Some(server),
            addr,
            _dir: dir,
        },
        log,
    )
}

fn spawn_sender(label: &str, receiver_addr: &str) -> LocalNode {
    let dir = TempDirGuard::new(label);
    let wal = LocalWalDataLog::open(dir.path().join("wal.log"), DurabilityMode::InMemory)
        .expect("open sender log");
    let mut remote_regions = HashMap::new();
    remote_regions.insert("us-west".into(), receiver_addr.to_string());
    let cfg = DataServiceConfig {
        region_name: "us-east".into(),
        region_id: 1,
        remote_regions,
        blackout_failure_threshold: 1,
        ..DataServiceConfig::default()
    };
    let svc = Arc::new(
        DataService::open(
            cfg,
            Arc::new(wal),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open sender DataService"),
    );
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind sender DataServer")
        .with_reaper(false)
        .spawn();
    let addr = server.bound_addr().to_string();
    LocalNode {
        svc,
        server: Some(server),
        addr,
        _dir: dir,
    }
}

fn durable_regional_req(kind: ObjectKind, ns: &str, name: &str) -> CreateOrOpenReq {
    let mut req = CreateOrOpenReq::named(kind, ns, name);
    req.durable_default = true;
    req
}

fn global_req(kind: ObjectKind, ns: &str, name: &str, home_region: &str) -> CreateOrOpenReq {
    let mut req = CreateOrOpenReq::named(kind, ns, name);
    req.consistency = Consistency::Global;
    req.home_region = home_region.to_string();
    req
}

#[test]
fn local_durable_counter_held_gate_keeps_peer_healthy_and_converges() {
    let (receiver, recv_log) = spawn_local_receiver("local-ctr-gate-recv");
    let sender = spawn_sender("local-ctr-gate-send", &receiver.addr);

    let mut rc = connect_client(&receiver.addr);
    let mut sc = connect_client(&sender.addr);

    let recv_c = rc
        .create_or_open(&durable_regional_req(ObjectKind::Counter, "ns", "c"))
        .unwrap()
        .object_id;
    let recv_other = rc
        .create_or_open(&durable_regional_req(ObjectKind::Counter, "ns", "other"))
        .unwrap()
        .object_id;
    let recv_global = rc
        .create_or_open(&global_req(ObjectKind::Counter, "ns", "g", "us-west"))
        .unwrap()
        .object_id;
    rc.counter_set(recv_global, 77, false).unwrap();

    let send_c = sc
        .create_or_open(&durable_regional_req(ObjectKind::Counter, "ns", "c"))
        .unwrap()
        .object_id;
    let send_other = sc
        .create_or_open(&durable_regional_req(ObjectKind::Counter, "ns", "other"))
        .unwrap()
        .object_id;
    let send_global = sc
        .create_or_open(&global_req(ObjectKind::Counter, "ns", "g", "us-west"))
        .unwrap()
        .object_id;

    sc.counter_add(send_c, 5, false).unwrap();
    sc.counter_add(send_other, 3, false).unwrap();

    // Hold `c`'s durable_gate on the receiver inside `CounterSet` -> `commit_serial` -> `append`.
    let (entered_rx, release_tx) = recv_log.arm_hold_append();
    let recv_addr = receiver.addr.clone();
    let blocker = thread::spawn(move || {
        let mut c = connect_client(&recv_addr);
        c.counter_set(recv_c, 20, true)
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("receiver CounterSet entered append holding durable_gate");

    let started = Instant::now();
    let synced = sender.svc.sync_cross_region_once();
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "sync_cross_region_once stalled for {elapsed:?} while receiver durable_gate was held"
    );
    assert_eq!(synced, 1, "only unrelated counter `other` should sync");
    assert_eq!(
        sender.svc.remote_region_health("us-west"),
        Some(RegionHealth::Healthy),
        "peer must stay Healthy at blackout_failure_threshold=1 when one object is busy"
    );
    assert_eq!(
        sc.counter_get(send_global, false).unwrap(),
        77,
        "forwarded read of unrelated Global object must succeed"
    );
    assert_eq!(
        rc.counter_get(recv_other, false).unwrap(),
        3,
        "unrelated counter `other` must sync immediately"
    );

    // Release the held durable write and verify `c` converges on the next sync pass.
    release_tx.send(()).unwrap();
    blocker
        .join()
        .expect("blocker thread joined")
        .expect("held CounterSet committed");

    let synced_after = sender.svc.sync_cross_region_once();
    assert_eq!(
        synced_after, 1,
        "`c` dirty generation must be retained and synced"
    );
    assert_eq!(
        rc.counter_get(recv_c, false).unwrap(),
        25,
        "receiver counter must reflect held set (20) + sender delta (+5)"
    );
}

#[test]
fn local_durable_counter_parked_apply_keeps_peer_healthy_and_converges() {
    let (receiver, recv_log) = spawn_local_receiver("local-ctr-park-recv");
    let sender = spawn_sender("local-ctr-park-send", &receiver.addr);

    let mut rc = connect_client(&receiver.addr);
    let mut sc = connect_client(&sender.addr);

    let recv_c = rc
        .create_or_open(&durable_regional_req(ObjectKind::Counter, "ns", "c"))
        .unwrap()
        .object_id;
    let recv_other = rc
        .create_or_open(&durable_regional_req(ObjectKind::Counter, "ns", "other"))
        .unwrap()
        .object_id;
    let recv_global = rc
        .create_or_open(&global_req(ObjectKind::Counter, "ns", "g", "us-west"))
        .unwrap()
        .object_id;
    rc.counter_set(recv_global, 88, false).unwrap();

    let send_c = sc
        .create_or_open(&durable_regional_req(ObjectKind::Counter, "ns", "c"))
        .unwrap()
        .object_id;
    let send_other = sc
        .create_or_open(&durable_regional_req(ObjectKind::Counter, "ns", "other"))
        .unwrap()
        .object_id;
    let send_global = sc
        .create_or_open(&global_req(ObjectKind::Counter, "ns", "g", "us-west"))
        .unwrap()
        .object_id;

    sc.counter_add(send_c, 5, false).unwrap();
    sc.counter_add(send_other, 4, false).unwrap();

    // Park a pipelined CounterAdd in `c.pending_applies` with `c.durable_gate` released.
    recv_log.arm_park_next_wait();
    assert!(matches!(
        rc.counter_add(recv_c, 10, true),
        Err(DataError::Timeout(_))
    ));

    let started = Instant::now();
    let synced = sender.svc.sync_cross_region_once();
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "sync_cross_region_once stalled for {elapsed:?} on a parked apply"
    );
    assert_eq!(synced, 1, "only unrelated counter `other` should sync");
    assert_eq!(
        sender.svc.remote_region_health("us-west"),
        Some(RegionHealth::Healthy),
        "peer must stay Healthy when one object has a parked apply"
    );
    assert_eq!(sc.counter_get(send_global, false).unwrap(), 88);
    assert_eq!(rc.counter_get(recv_other, false).unwrap(), 4);

    // Release the parked write; next sync pass drains it and merges sender's delta.
    recv_log.release_parked();
    let synced_after = sender.svc.sync_cross_region_once();
    assert_eq!(
        synced_after, 1,
        "`c` dirty generation must be retained and synced"
    );
    assert_eq!(
        rc.counter_get(recv_c, false).unwrap(),
        15,
        "receiver counter must reflect parked add (+10) + sender delta (+5)"
    );
}

#[test]
fn local_durable_dict_held_gate_and_parked_apply_keep_peer_healthy_and_converge() {
    let (receiver, recv_log) = spawn_local_receiver("local-dict-recv");
    let sender = spawn_sender("local-dict-send", &receiver.addr);

    let mut rc = connect_client(&receiver.addr);
    let mut sc = connect_client(&sender.addr);

    let recv_d = rc
        .create_or_open(&durable_regional_req(ObjectKind::Dict, "ns", "d"))
        .unwrap()
        .object_id;
    let recv_other = rc
        .create_or_open(&durable_regional_req(ObjectKind::Dict, "ns", "other"))
        .unwrap()
        .object_id;
    let recv_global = rc
        .create_or_open(&global_req(ObjectKind::Dict, "ns", "g", "us-west"))
        .unwrap()
        .object_id;
    rc.dict_put(recv_global, &[("gk", "gv")], false).unwrap();
    rc.dict_put(recv_d, &[("seed", "v0")], true).unwrap();

    let send_d = sc
        .create_or_open(&durable_regional_req(ObjectKind::Dict, "ns", "d"))
        .unwrap()
        .object_id;
    let send_other = sc
        .create_or_open(&durable_regional_req(ObjectKind::Dict, "ns", "other"))
        .unwrap()
        .object_id;
    let send_global = sc
        .create_or_open(&global_req(ObjectKind::Dict, "ns", "g", "us-west"))
        .unwrap()
        .object_id;

    sc.dict_put(send_d, &[("k1", "v1")], false).unwrap();
    sc.dict_put(send_other, &[("ok", "ov")], false).unwrap();

    // Part 1: Hold `d`'s durable_gate via `DictClear` -> `commit_serial` -> `append`.
    let (entered_rx, release_tx) = recv_log.arm_hold_append();
    let recv_addr = receiver.addr.clone();
    let blocker = thread::spawn(move || {
        let mut c = connect_client(&recv_addr);
        c.dict_clear(recv_d, true)
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("receiver DictClear entered append holding durable_gate");

    let started = Instant::now();
    let synced = sender.svc.sync_cross_region_once();
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "sync_cross_region_once stalled for {elapsed:?} while receiver dict durable_gate was held"
    );
    assert_eq!(synced, 1, "only unrelated dict `other` should sync");
    assert_eq!(
        sender.svc.remote_region_health("us-west"),
        Some(RegionHealth::Healthy)
    );
    let g_items = sc.dict_get(send_global, &["gk"], false).unwrap();
    assert_eq!(g_items[0].as_ref().unwrap().value, b"gv");
    let other_items = rc.dict_get(recv_other, &["ok"], false).unwrap();
    assert_eq!(other_items[0].as_ref().unwrap().value, b"ov");

    release_tx.send(()).unwrap();
    blocker
        .join()
        .expect("blocker joined")
        .expect("held DictClear committed");

    assert_eq!(sender.svc.sync_cross_region_once(), 1);
    let d_items = rc.dict_get(recv_d, &["k1"], false).unwrap();
    assert_eq!(d_items[0].as_ref().unwrap().value, b"v1");

    // Part 2: Park a pipelined `DictPut` in `d.pending_applies` with `durable_gate` released,
    // and also verify a `Recovering` peer stays `Recovering` (neither Blackout nor premature Healthy).
    sc.dict_put(send_d, &[("k2", "v2")], false).unwrap();
    recv_log.arm_park_next_wait();
    assert!(matches!(
        rc.dict_put(recv_d, &[("parked_k", "parked_v")], true),
        Err(DataError::Timeout(_))
    ));
    sender
        .svc
        .set_remote_region_health("us-west", RegionHealth::Recovering);

    let started = Instant::now();
    let _ = sender.svc.sync_cross_region_once();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "sync_cross_region_once stalled for {elapsed:?} on parked dict apply"
    );
    assert_eq!(
        sender.svc.remote_region_health("us-west"),
        Some(RegionHealth::Recovering),
        "Recovering peer must stay Recovering when one object answers TxConflict"
    );

    recv_log.release_parked();
    let _ = sender.svc.sync_cross_region_once();
    assert_eq!(
        sender.svc.remote_region_health("us-west"),
        Some(RegionHealth::Healthy),
        "Recovering peer must promote to Healthy once all objects sync"
    );
    let d_items = rc.dict_get(recv_d, &["k2", "parked_k"], false).unwrap();
    assert_eq!(d_items[0].as_ref().unwrap().value, b"v2");
    assert_eq!(d_items[1].as_ref().unwrap().value, b"parked_v");
}

struct RaftReceiverCluster {
    nodes: HashMap<NodeId, Arc<RaftNode<DataRaftStateMachine>>>,
    raft_logs: HashMap<NodeId, Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>>,
    _clock: Arc<ManualClock>,
    _dir: TempDirGuard,
}

impl RaftReceiverCluster {
    fn start_3node(label: &str) -> Self {
        let dir = TempDirGuard::new(label);
        let clock = Arc::new(ManualClock::new(1_000));
        let ids: [NodeId; 3] = [1, 2, 3];

        let mut bounds: Vec<BoundRaftNode<DataRaftStateMachine>> = Vec::with_capacity(3);
        let mut raft_addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);
        for &id in &ids {
            let b = BoundRaftNode::bind_ephemeral().expect("bind ephemeral raft port");
            raft_addrs.push((id, b.addr));
            bounds.push(b);
        }
        let cluster_cfg = ClusterConfig::voters_only(raft_addrs);

        let mut nodes = HashMap::new();
        let mut raft_logs = HashMap::new();
        for (id, b) in ids.into_iter().zip(bounds) {
            let state_dir = dir.path().join(format!("node-{id}"));
            let mut rcfg = RaftConfig::new(
                id,
                cluster_cfg.clone(),
                WalDurability::InMemory,
                Some(state_dir),
            );
            rcfg.heartbeat_interval_ms = 25;
            rcfg.election_timeout_min_ms = ELECTION_TIMEOUT_MIN_MS;
            rcfg.election_timeout_max_ms = ELECTION_TIMEOUT_MIN_MS * 2;
            rcfg.check_quorum_timeout_ms = SLOW_DISK_CHECK_QUORUM_MS;
            let sm = DataRaftStateMachine::new("us-west", 2);
            let node = Arc::new(RaftNode::spawn(rcfg, sm, Some(b)).expect("spawn RaftNode"));
            let raft_log = Arc::new(RaftDataLog::from_node(Arc::clone(&node)));
            nodes.insert(id, node);
            raft_logs.insert(id, raft_log);
        }

        Self {
            nodes,
            raft_logs,
            _clock: clock,
            _dir: dir,
        }
    }

    fn wait_for_leader(&self, timeout: Duration) -> NodeId {
        let mut found = None;
        wait_until(timeout, "Raft leader election", || {
            for (&id, node) in &self.nodes {
                if node.is_leader() && node.read_index().is_ok() {
                    found = Some(id);
                    return true;
                }
            }
            false
        });
        found.unwrap()
    }
}

impl Drop for RaftReceiverCluster {
    fn drop(&mut self) {
        for node in self.nodes.values() {
            node.kill();
        }
    }
}

#[test]
fn replicated_raft_counter_and_dict_busy_keep_peer_healthy_and_converge() {
    let cluster = RaftReceiverCluster::start_3node("raft-sync-busy");
    let leader_id = cluster.wait_for_leader(Duration::from_secs(10));
    let recv_log = Arc::new(ControllableLog::new(SharedRaftLog(Arc::clone(
        &cluster.raft_logs[&leader_id],
    ))));
    let recv_cfg = DataServiceConfig {
        region_name: "us-west".into(),
        region_id: 2,
        raft_compact_bytes: 0,
        ..DataServiceConfig::default()
    };
    let recv_svc = Arc::new(
        DataService::open(
            recv_cfg,
            Arc::clone(&recv_log) as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open Raft receiver DataService"),
    );
    let recv_srv = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::clone(&recv_svc),
    )
    .expect("bind Raft receiver DataServer")
    .with_reaper(false)
    .spawn();
    let recv_addr = recv_srv.bound_addr().to_string();

    let sender = spawn_sender("raft-sync-busy-send", &recv_addr);

    let mut rc = connect_client(&recv_addr);
    let mut sc = connect_client(&sender.addr);

    // Create Regional counter `c`, Regional dict `d`, unrelated counter `other`, and Global `g`.
    let recv_c = rc
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "ns", "c"))
        .unwrap()
        .object_id;
    let recv_d = rc
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ns", "d"))
        .unwrap()
        .object_id;
    let recv_other = rc
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "ns", "other"))
        .unwrap()
        .object_id;
    let recv_global = rc
        .create_or_open(&global_req(ObjectKind::Counter, "ns", "g", "us-west"))
        .unwrap()
        .object_id;
    rc.counter_set(recv_global, 99, false).unwrap();

    let send_c = sc
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "ns", "c"))
        .unwrap()
        .object_id;
    let send_d = sc
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ns", "d"))
        .unwrap()
        .object_id;
    let send_other = sc
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "ns", "other"))
        .unwrap()
        .object_id;
    let send_global = sc
        .create_or_open(&global_req(ObjectKind::Counter, "ns", "g", "us-west"))
        .unwrap()
        .object_id;

    // --- 1. Replicated Counter with parked apply (gate released) ---
    sc.counter_add(send_c, 7, false).unwrap();
    sc.counter_add(send_other, 2, false).unwrap();

    recv_log.arm_park_next_wait();
    assert!(matches!(
        rc.counter_add(recv_c, 11, true),
        Err(DataError::Timeout(_))
    ));

    // Empty replicated SyncCounterDelta must also return TxConflict immediately instead of blocking.
    let empty_started = Instant::now();
    assert!(
        matches!(
            rc.sync_counter_delta("ns", "c", 1, &[]),
            Err(DataError::TxConflict(_))
        ),
        "empty replicated SyncCounterDelta must answer TxConflict while pending_applies is non-empty"
    );
    assert!(empty_started.elapsed() < Duration::from_secs(1));

    let started = Instant::now();
    let synced = sender.svc.sync_cross_region_once();
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "Raft sync_cross_region_once stalled for {elapsed:?} on parked counter apply"
    );
    assert_eq!(synced, 1, "only unrelated `other` should sync");
    assert_eq!(
        sender.svc.remote_region_health("us-west"),
        Some(RegionHealth::Healthy)
    );
    assert_eq!(sc.counter_get(send_global, false).unwrap(), 99);
    assert_eq!(rc.counter_get(recv_other, false).unwrap(), 2);

    recv_log.release_parked();
    assert_eq!(sender.svc.sync_cross_region_once(), 1);
    assert_eq!(
        rc.counter_get(recv_c, false).unwrap(),
        18,
        "replicated counter must converge to parked (+11) + sender (+7)"
    );

    // --- 2. Replicated Dict with parked apply (gate released) ---
    sc.dict_put(send_d, &[("rk1", "rv1")], false).unwrap();
    sc.counter_add(send_other, 3, false).unwrap();

    recv_log.arm_park_next_wait();
    assert!(matches!(
        rc.dict_put(recv_d, &[("local_k", "local_v")], true),
        Err(DataError::Timeout(_))
    ));

    let started = Instant::now();
    let synced = sender.svc.sync_cross_region_once();
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "Raft sync_cross_region_once stalled for {elapsed:?} on parked dict apply"
    );
    assert_eq!(synced, 1, "only unrelated `other` should sync");
    assert_eq!(
        sender.svc.remote_region_health("us-west"),
        Some(RegionHealth::Healthy)
    );
    assert_eq!(sc.counter_get(send_global, false).unwrap(), 99);
    assert_eq!(rc.counter_get(recv_other, false).unwrap(), 5);

    recv_log.release_parked();
    assert_eq!(sender.svc.sync_cross_region_once(), 1);
    let items = rc.dict_get(recv_d, &["rk1", "local_k"], false).unwrap();
    assert_eq!(items[0].as_ref().unwrap().value, b"rv1");
    assert_eq!(items[1].as_ref().unwrap().value, b"local_v");

    // --- 3. Replicated Dict with held durable_gate (`DictClear`) ---
    sc.dict_put(send_d, &[("rk2", "rv2")], false).unwrap();
    sc.counter_add(send_other, 4, false).unwrap();

    let (entered_rx, release_tx) = recv_log.arm_hold_wait_synced();
    let recv_addr_clone = recv_addr.clone();
    let blocker = thread::spawn(move || {
        let mut c = connect_client(&recv_addr_clone);
        c.dict_clear(recv_d, true)
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("replicated DictClear entered wait_synced_index holding durable_gate");

    let started = Instant::now();
    let synced = sender.svc.sync_cross_region_once();
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "Raft sync_cross_region_once stalled for {elapsed:?} while dict durable_gate was held"
    );
    assert_eq!(synced, 1, "only unrelated `other` should sync");
    assert_eq!(
        sender.svc.remote_region_health("us-west"),
        Some(RegionHealth::Healthy)
    );
    assert_eq!(sc.counter_get(send_global, false).unwrap(), 99);
    assert_eq!(rc.counter_get(recv_other, false).unwrap(), 9);

    release_tx.send(()).unwrap();
    blocker
        .join()
        .expect("blocker joined")
        .expect("held replicated DictClear committed");

    assert_eq!(sender.svc.sync_cross_region_once(), 1);
    let items = rc.dict_get(recv_d, &["rk2"], false).unwrap();
    assert_eq!(items[0].as_ref().unwrap().value, b"rv2");

    recv_srv.shutdown();
}
