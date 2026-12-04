//! Export boundaries on the serving copy while a timed-out Raft write resolves.
use super::abandoned::{serve_without_reaper, three_voters};
use super::*;
use crate::{DataClient, DataServerHandle, ManualClock};
use std::cell::Cell;
use std::sync::mpsc;
use std::thread;

type Hook = Box<dyn FnOnce() + Send>;
thread_local! {
    pub(super) static BEFORE_ADD: Cell<Option<Hook>> = const { Cell::new(None) };
    pub(super) static BEFORE_CAPTURE_MARK: Cell<Option<Hook>> = const { Cell::new(None) };
    pub(super) static AFTER_CAPTURE_ENTRY: Cell<Option<Hook>> = const { Cell::new(None) };
    pub(super) static AFTER_COLLECT: Cell<Option<Hook>> = const { Cell::new(None) };
    pub(super) static AFTER_EXPIRY: Cell<Option<Hook>> = const { Cell::new(None) };
    pub(crate) static PANIC_AFTER_KEY: Cell<bool> = const { Cell::new(false) };
    pub(super) static DURING_UNWIND: Cell<Option<Hook>> = const { Cell::new(None) };
}

pub(crate) struct AfterDictUnlock;

impl Drop for AfterDictUnlock {
    fn drop(&mut self) {
        if thread::panicking()
            && let Some(pause) = DURING_UNWIND.take()
        {
            pause();
        }
    }
}

const WAIT: Duration = Duration::from_secs(8);

pub(super) fn pause() -> (Hook, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered, at_cut) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let hook = Box::new(move || {
        entered.send(()).unwrap();
        // A failed parent assertion must also let a held unwind proceed to abort.
        assert!(
            resume.recv_timeout(WAIT).is_ok() || thread::panicking(),
            "test pause timed out"
        );
    });
    (hook, at_cut, release)
}

fn dict_req() -> CreateOrOpenReq {
    let mut req = CreateOrOpenReq::named(ObjectKind::Dict, "export", "dict");
    req.durable_default = true;
    req
}

fn keys(service: &DataService, id: u64) -> Vec<Vec<u8>> {
    let entry = service.lookup_object_unchecked(id).unwrap();
    let PrimitiveBody::Dict(dict) = &entry.body else {
        unreachable!()
    };
    let mut keys = dict.keys(b"", 0, 10, None).keys;
    keys.sort();
    keys
}

fn source_config(peer: &str) -> DataServiceConfig {
    let mut cfg = DataServiceConfig::default();
    cfg.remote_regions.insert("away".into(), peer.into());
    cfg
}

fn peer() -> (DataServerHandle, u64) {
    let cfg = DataServiceConfig {
        region_name: "away".into(),
        region_id: 2,
        ..Default::default()
    };
    let svc = DataService::open(
        cfg,
        Arc::new(LocalWalDataLog::in_memory()),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(1000)),
    )
    .unwrap();
    let (server, mut client) = serve_without_reaper(svc);
    let id = client.create_or_open(&dict_req()).unwrap().object_id;
    (server, id)
}

struct Source {
    server: DataServerHandle,
    client: DataClient,
    nodes: Vec<Arc<RaftNode<DataRaftStateMachine>>>,
    leader: usize,
    clock: Arc<ManualClock>,
    dict: u64,
}

impl Source {
    fn new(peer: &str) -> Self {
        let (nodes, leader) = three_voters();
        let clock = Arc::new(ManualClock::new(1000));
        let log = RaftDataLog::new(nodes[leader].clone())
            .with_proposal_timeout(Duration::from_millis(250));
        let svc = DataService::with_raft_log(
            source_config(peer),
            Arc::new(log),
            Arc::new(MemoryStore::new()),
            clock.clone(),
        )
        .unwrap();
        let (server, mut client) = serve_without_reaper(svc);
        let dict = client.create_or_open(&dict_req()).unwrap().object_id;
        Self {
            nodes,
            leader,
            clock,
            server,
            client,
            dict,
        }
    }

    fn partition(&self, isolated: bool) {
        for (i, node) in self.nodes.iter().enumerate() {
            if i != self.leader {
                node.set_partitioned(isolated);
            }
        }
    }

    fn reconnect(&self, target: u64) -> bool {
        self.partition(false);
        let until = Instant::now() + WAIT;
        while self.nodes.iter().any(|n| n.applied_index() < target) {
            if Instant::now() >= until {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
        true
    }

    fn late_pair(&mut self) {
        let target = self.nodes[self.leader].applied_index() + 1;
        self.partition(true);
        assert!(matches!(
            self.client
                .dict_put(self.dict, &[("a", "A"), ("b", "B")], true),
            Err(DataError::Timeout(_))
        ));
        assert!(self.reconnect(target), "late write did not commit");
        let dict = self.dict;
        let follower = &self.nodes[(self.leader + 1) % 3];
        let observed = follower
            .query_state(move |sm| keys(sm.service(), dict))
            .unwrap();
        assert!(
            observed.contains(&b"a".to_vec()) && observed.contains(&b"b".to_vec()),
            "{observed:?}"
        );
        assert!(self.nodes[self.leader].is_leader());
    }

    fn capture(&self) -> Result<Vec<u8>, DataError> {
        let node = &self.nodes[self.leader];
        self.server
            .service()
            .encode_snapshot(node.applied_index(), node.leader_term())
    }

    fn start_capture(
        &mut self,
    ) -> (
        thread::JoinHandle<Result<Vec<u8>, DataError>>,
        mpsc::Sender<()>,
    ) {
        // With two logged objects the capture has another body to visit after its pause.
        let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "export", "other");
        req.durable_default = true;
        self.client.create_or_open(&req).unwrap();
        let (hook, at_cut, release) = pause();
        let service = self.server.service().clone();
        let node = &self.nodes[self.leader];
        let (idx, term) = (node.applied_index(), node.leader_term());
        let handle = thread::spawn(move || {
            AFTER_CAPTURE_ENTRY.set(Some(hook));
            service.capture_frozen_snapshot(idx, term)?.encode()
        });
        at_cut.recv_timeout(WAIT).unwrap();
        (handle, release)
    }
}

// Inspect any emitted image through the restore API, including on a failing control.
fn snapshot_keys(image: Result<Vec<u8>, DataError>, id: u64) -> Result<Vec<Vec<u8>>, DataError> {
    let restored = DataService::in_memory();
    restored.restore_snapshot(&image?).unwrap();
    Ok(keys(&restored, id))
}

fn refused<T>(result: &Result<T, DataError>) -> bool {
    matches!(result, Err(DataError::Timeout(msg)) if msg.contains("parked"))
}

#[test]
fn snapshot_refuses_an_outstanding_write_and_recovers_after_apply() {
    let (peer, peer_id) = peer();
    let mut src = Source::new(&peer.bound_addr().to_string());
    src.late_pair();
    let pending = snapshot_keys(src.capture(), src.dict);
    src.server.service().tick_reaper();
    let applied = snapshot_keys(src.capture(), src.dict).unwrap();
    assert_eq!(applied, [b"a", b"b"]);
    assert_eq!(src.server.service().sync_cross_region_once(), 1);
    assert_eq!(keys(peer.service(), peer_id), applied);
    assert!(refused(&pending), "{pending:?}");
}

#[test]
fn capture_started_before_a_parked_apply_finishes_is_refused() {
    let (peer, _) = peer();
    let mut src = Source::new(&peer.bound_addr().to_string());
    let (capture, release) = src.start_capture();
    let (pending_capture, release_pending) = src.start_capture();
    src.late_pair();
    release_pending.send(()).unwrap();
    let pending = snapshot_keys(pending_capture.join().unwrap(), src.dict);
    src.server.service().tick_reaper();
    release.send(()).unwrap();
    let result = snapshot_keys(capture.join().unwrap(), src.dict);
    assert!(refused(&pending), "{pending:?}");
    assert!(refused(&result), "{result:?}");
}

#[test]
fn overlapping_parked_applies_stay_visible_until_the_last_finishes() {
    let registry = ApplyQueues::default();
    let before = registry.parked_apply_mark().unwrap();
    registry.parked_apply_started();
    registry.parked_apply_started();
    assert_eq!(registry.parked_apply_mark(), None);
    assert!(
        registry
            .collect_deltas(|| panic!("collected during a parked apply"))
            .is_none()
    );
    registry.parked_apply_finished(0);
    assert_eq!(registry.parked_apply_mark(), None);
    registry.parked_apply_finished(0);
    assert!(
        registry
            .parked_apply_mark()
            .is_some_and(|mark| mark != before)
    );
}

#[test]
fn regional_collection_overlapped_by_a_parked_apply_keeps_its_dirty_keys() {
    let (peer, peer_id) = peer();
    let mut src = Source::new(&peer.bound_addr().to_string());
    src.client
        .dict_put(src.dict, &[("seed", "S")], true)
        .unwrap();
    let (hook, at_cut, release) = pause();
    let service = src.server.service().clone();
    let sync = thread::spawn(move || {
        AFTER_COLLECT.set(Some(hook));
        service.sync_cross_region_once()
    });
    at_cut.recv_timeout(WAIT).unwrap();
    src.late_pair();
    src.server.service().tick_reaper();
    release.send(()).unwrap();
    let sent = sync.join().unwrap();
    let before = keys(peer.service(), peer_id);
    assert_eq!(src.server.service().sync_cross_region_once(), 1);
    assert_eq!(
        keys(peer.service(), peer_id),
        [b"a".as_slice(), b"b", b"seed"]
    );
    assert_eq!((sent, before), (0, vec![]));
}

#[test]
fn snapshot_between_piggybacked_expiry_and_put_is_refused() {
    let (peer, _) = peer();
    let mut src = Source::new(&peer.bound_addr().to_string());
    let q = src
        .client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "export", "q"))
        .unwrap()
        .object_id;
    src.client
        .queue_put_batch_with_max_wait(q, &["expired"], 15, true)
        .unwrap();
    src.clock.advance_ms(20);
    let entry = src.server.service().lookup_object_unchecked(q).unwrap();
    let PrimitiveBody::Queue(queue) = &entry.body else {
        unreachable!()
    };
    assert_eq!(queue.stats(src.clock.now_unix_ms()).total_expired, 1);
    let target = src.nodes[src.leader].applied_index() + 1;
    src.partition(true);
    assert!(matches!(
        src.client.queue_put_batch(q, &["replacement"], true),
        Err(DataError::Timeout(_))
    ));
    assert!(src.reconnect(target), "late write did not commit");
    let service = src.server.service().clone();
    let term = src.nodes[src.leader].leader_term();
    let (tx, rx) = mpsc::channel();
    AFTER_EXPIRY.set(Some(Box::new(move || {
        tx.send(service.encode_snapshot(target, term)).unwrap();
    })));
    src.server.service().tick_reaper();
    let capture = rx.recv_timeout(WAIT).unwrap();
    let end = queue.stats(src.clock.now_unix_ms());
    assert_eq!((end.queued, end.total_expired), (1, 1));
    if let Ok(bytes) = &capture {
        let restored = DataService::in_memory();
        let (idx, _) = restored.restore_snapshot(bytes).unwrap();
        let entry = restored.lookup_object_unchecked(q).unwrap();
        let PrimitiveBody::Queue(queue) = &entry.body else {
            unreachable!()
        };
        let stats = queue.stats(src.clock.now_unix_ms());
        panic!(
            "restored index {idx} queued {} expired {}",
            stats.queued, stats.total_expired
        );
    }
    assert!(refused(&capture));
}

#[cfg(unix)]
#[test]
fn resolver_unwind_refuses_both_snapshots_and_regional_export_until_abort() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Child, Command};
    const CHILD: &str = "RVISOR_TEST_PARKED_EXPORT_PEER";

    if let Ok(addr) = std::env::var(CHILD) {
        let mut peer = DataClient::connect_str(&addr).unwrap();
        peer.set_timeouts(Some(WAIT), Some(WAIT)).unwrap();
        let peer_id = peer.create_or_open(&dict_req()).unwrap().object_id;
        let mut src = Source::new(&addr);
        let (capture, release_capture) = src.start_capture();
        src.late_pair();
        // The abort takes all three in-memory voters down. Save their actual application
        // records so the parent can reopen a source while the same healthy peer stays up.
        let log =
            LocalWalDataLog::open("wal", crate::DurabilityMode::WalFdatasyncGroupCommit).unwrap();
        for record in src.server.service().log().replay_from(1).unwrap() {
            log.append(&record.payload).unwrap();
        }
        drop(log);
        let (hook, in_unwind, release_unwind) = pause();
        let resolver = src.server.service().clone();
        let tick = thread::spawn(move || {
            DURING_UNWIND.set(Some(hook));
            PANIC_AFTER_KEY.set(true);
            resolver.tick_reaper()
        });
        in_unwind.recv_timeout(WAIT).unwrap();
        assert_eq!(keys(src.server.service(), src.dict), [b"a"]);
        release_capture.send(()).unwrap();
        let across = snapshot_keys(capture.join().unwrap(), src.dict);
        let during = snapshot_keys(src.capture(), src.dict);
        let sent = src.server.service().sync_cross_region_once();
        let before = peer.dict_get(peer_id, &["a", "b"], false).unwrap();
        eprintln!("across={across:?} during={during:?} sent={sent} peer={before:?}");
        if refused(&across) && refused(&during) && sent == 0 && before == [None, None] {
            std::fs::write("observed", []).unwrap();
        }
        release_unwind.send(()).unwrap();
        tick.join().unwrap();
        panic!("resolver returned after its apply panicked");
    }

    struct Reap(Child);
    impl Drop for Reap {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let dir = super::tests::fresh_dir("parked-export");
    let (peer, id) = peer();
    let addr = peer.bound_addr().to_string();
    let stderr = dir.path().join("stderr");
    let mut child = Reap(Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "service::parked_export::resolver_unwind_refuses_both_snapshots_and_regional_export_until_abort", "--nocapture"])
        .current_dir(dir.path()).env(CHILD, &addr).env("RUST_BACKTRACE","0")
        .stderr(std::fs::File::create(&stderr).unwrap())
        .spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(35);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "resolver child timed out");
        thread::sleep(Duration::from_millis(10));
    };
    let diagnostic = std::fs::read_to_string(stderr).unwrap();
    assert_eq!(status.signal(), Some(6), "{status}: {diagnostic}");
    assert!(
        diagnostic.contains("durable apply panicked for object"),
        "{diagnostic}"
    );
    let before = keys(peer.service(), id);
    let log = LocalWalDataLog::open(
        dir.path().join("wal"),
        crate::DurabilityMode::WalFdatasyncGroupCommit,
    )
    .unwrap();
    let replay = DataService::open(
        source_config(&addr),
        Arc::new(log),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(1000)),
    )
    .unwrap();
    assert_eq!(replay.sync_cross_region_once(), 1, "{diagnostic}");
    assert_eq!(keys(peer.service(), id), [b"a", b"b"]);
    assert!(
        dir.path().join("observed").is_file() && before.is_empty(),
        "{diagnostic}"
    );
}

#[test]
fn sleeping_consumer_receives_late_put_and_completed_state_can_be_exported() {
    let (peer, peer_id) = peer();
    let mut src = Source::new(&peer.bound_addr().to_string());
    src.client.dict_put(src.dict, &[("a", "A")], true).unwrap();
    let mut req = CreateOrOpenReq::named(ObjectKind::Queue, "export", "q");
    req.durable_default = true;
    let q = src.client.create_or_open(&req).unwrap().object_id;
    let mut reader = DataClient::connect(src.server.bound_addr()).unwrap();
    reader.set_timeouts(Some(WAIT), Some(WAIT)).unwrap();
    let got = thread::spawn(move || {
        reader
            .queue_get(q, "reader", 1, 30_000, 60_000, true)
            .unwrap()
    });
    let deadline = Instant::now() + WAIT;
    while !src.server.service().queue_has_waiters(q) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    let target = src.nodes[src.leader].applied_index() + 1;
    src.partition(true);
    assert!(matches!(
        src.client.queue_put_batch(q, &["late"], true),
        Err(DataError::Timeout(_))
    ));
    assert!(src.reconnect(target), "late write did not commit");
    src.server.service().tick_reaper();
    let got = got.join().unwrap();
    assert_eq!(
        got.iter().map(|x| x.payload.as_slice()).collect::<Vec<_>>(),
        [b"late"]
    );
    let replay = DataService::in_memory();
    replay.restore_snapshot(&src.capture().unwrap()).unwrap();
    let entry = replay.lookup_object_unchecked(q).unwrap();
    let PrimitiveBody::Queue(queue) = &entry.body else {
        unreachable!()
    };
    let stats = queue.stats(src.clock.now_unix_ms());
    assert_eq!((stats.queued, stats.total_acked), (0, 1));
    assert_eq!(src.server.service().sync_cross_region_once(), 1);
    assert_eq!(keys(peer.service(), peer_id), [b"a"]);
}

// Replay from the position actually encoded in the image, including on the unpatched control.
fn replay_counter(image: Vec<u8>, log: &dyn DataLog, id: u64) -> (usize, i64) {
    use rvisor_infra_log::raft::StateMachine;
    let mut replica = DataRaftStateMachine::default();
    replica.restore_snapshot(&image).unwrap();
    let suffix = log.replay_from(replica.last_applied_index() + 1).unwrap();
    for record in &suffix {
        assert!(
            replica
                .apply(record.index, record.term, &record.payload)
                .is_empty()
        );
    }
    let entry = replica.service().lookup_object_unchecked(id).unwrap();
    let PrimitiveBody::Counter(counter) = &entry.body else {
        unreachable!()
    };
    (suffix.len(), counter.get())
}

fn stale_counter_capture(pause_before_mark: bool) {
    let (peer, _) = peer();
    let mut src = Source::new(&peer.bound_addr().to_string());
    let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "export", "counter");
    req.durable_default = true;
    let id = src.client.create_or_open(&req).unwrap().object_id;
    src.partition(true);
    assert!(matches!(
        src.client.counter_add(id, 7, true),
        Err(DataError::Timeout(_))
    ));
    let node = &src.nodes[src.leader];
    let (index, term) = (node.applied_index(), node.leader_term());
    let service = src.server.service();
    let resolve = || {
        let committed = src.reconnect(index + 1);
        service.tick_reaper();
        committed
    };
    let stale = if pause_before_mark {
        let (hook, at_cut, release) = pause();
        thread::scope(|scope| {
            let capture = scope.spawn(move || {
                BEFORE_CAPTURE_MARK.set(Some(hook));
                service.encode_snapshot(index, term)
            });
            let entered = at_cut.recv_timeout(WAIT);
            let committed = entered.is_ok() && resolve();
            let released = release.send(());
            let image = capture.join().unwrap();
            entered.unwrap();
            released.unwrap();
            assert!(committed, "late add did not commit");
            image
        })
    } else {
        assert!(resolve(), "late add did not commit");
        service.encode_snapshot(index, term)
    };
    let fresh = src.capture().unwrap();
    // Give the fresh image a real suffix too.
    src.client
        .dict_put(src.dict, &[("later", "value")], true)
        .unwrap();
    let log = service.log().as_ref();
    assert_eq!(replay_counter(fresh, log, id), (1, 7));
    let stale = stale.map(|image| replay_counter(image, log, id));
    assert!(matches!(stale, Err(DataError::Timeout(_))), "{stale:?}");
}

#[test]
fn snapshot_refuses_an_index_sampled_before_a_late_add() {
    stale_counter_capture(false);
}

#[test]
fn snapshot_refuses_a_late_add_settled_before_its_first_mark() {
    stale_counter_capture(true);
}

#[test]
fn snapshot_after_the_last_parked_put_can_pass_a_waiting_put() {
    let (peer, _) = peer();
    let mut src = Source::new(&peer.bound_addr().to_string());
    src.late_pair();
    let node = &src.nodes[src.leader];
    let (index, term) = (node.applied_index(), node.leader_term());
    let entry = src
        .server
        .service()
        .lookup_object_unchecked(src.dict)
        .unwrap();
    src.partition(true);
    let id = src.dict;
    let mut writer = DataClient::connect(src.server.bound_addr()).unwrap();
    writer.set_timeouts(Some(WAIT), Some(WAIT)).unwrap();
    let put = thread::spawn(move || writer.dict_put(id, &[("later", "value")], true));
    let until = Instant::now() + WAIT;
    while Instant::now() < until {
        let submitted = {
            let queue = entry.pending_applies.inner.lock().unwrap();
            queue.slots.len() == 2 && queue.slots[1].sync_tok != 0
        };
        if submitted {
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
    src.server.service().tick_reaper();
    let waiting = {
        let queue = entry.pending_applies.inner.lock().unwrap();
        queue.slots.len() == 1 && queue.slots[0].status == ApplySlotStatus::Waiting
    };
    let committed = node.applied_index();
    let image = src.server.service().encode_snapshot(index, term);
    src.partition(false);
    let written = put.join().unwrap();
    written.unwrap();
    assert!(waiting);
    assert_eq!(committed, index);
    assert_eq!(snapshot_keys(image, id).unwrap(), [b"a", b"b"]);
}

#[test]
fn recovering_peer_gets_a_key_committed_during_the_steady_send() {
    struct PauseNextAppend {
        inner: LocalWalDataLog,
        hook: Mutex<Option<Hook>>,
    }
    impl DataLog for PauseNextAppend {
        fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
            let hook = self.hook.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
            self.inner.append(payload)
        }
        fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
            self.inner.append_batch(payloads)
        }
        fn replay_from(&self, from_index: u64) -> Result<Vec<crate::DataLogEntry>, DataError> {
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
    }

    let steady_log = Arc::new(PauseNextAppend {
        inner: LocalWalDataLog::in_memory(),
        hook: Mutex::new(None),
    });
    let steady_svc = DataService::open(
        DataServiceConfig {
            region_name: "away".into(),
            region_id: 2,
            ..Default::default()
        },
        steady_log.clone(),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(1000)),
    )
    .unwrap();
    let (steady, mut steady_client) = serve_without_reaper(steady_svc);
    let steady_id = steady_client.create_or_open(&dict_req()).unwrap().object_id;
    let (recovering, recovering_id) = peer();
    let mut cfg = source_config(&steady.bound_addr().to_string());
    cfg.remote_regions
        .insert("recovering".into(), recovering.bound_addr().to_string());
    let (source, mut client) = serve_without_reaper(
        DataService::open(
            cfg,
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(ManualClock::new(1000)),
        )
        .unwrap(),
    );
    let id = client.create_or_open(&dict_req()).unwrap().object_id;
    client.dict_put(id, &[("seed", "S")], true).unwrap();
    let service = source.service();
    service.set_remote_region_health("recovering", RegionHealth::Recovering);
    // Pause the incoming merge while it commits on the steady peer.
    let (hook, at_peer, release) = pause();
    *steady_log.hook.lock().unwrap() = Some(hook);
    let sync = thread::spawn({
        let service = service.clone();
        move || service.sync_cross_region_once()
    });
    at_peer.recv_timeout(WAIT).unwrap();
    let put = client.dict_put(id, &[("later", "value")], true);
    release.send(()).unwrap();
    let sent = sync.join().unwrap();
    put.unwrap();
    assert_eq!(sent, 2);
    assert_eq!(keys(steady.service(), steady_id), [b"seed"]);
    assert_eq!(
        service.remote_region_health("recovering"),
        Some(RegionHealth::Healthy)
    );
    assert_eq!(
        keys(recovering.service(), recovering_id),
        [b"later".as_slice(), b"seed"]
    );
}

#[test]
fn parked_apply_during_full_collection_keeps_the_dirty_seed_and_recovery() {
    let (peer, id) = peer();
    let mut src = Source::new(&peer.bound_addr().to_string());
    src.client
        .dict_put(src.dict, &[("seed", "S")], true)
        .unwrap();
    src.late_pair();
    let service = src.server.service();
    service.set_remote_region_health("away", RegionHealth::Recovering);
    let resolver = service.clone();
    AFTER_COLLECT.set(Some(Box::new(move || {
        AFTER_COLLECT.set(Some(Box::new(move || resolver.tick_reaper())));
    })));
    let sent = service.sync_cross_region_once();
    let entry = service.lookup_object_unchecked(src.dict).unwrap();
    let PrimitiveBody::Dict(dict) = &entry.body else {
        unreachable!()
    };
    let (_, dirty) = dict.export_dirty_deltas_with_gen(&service.spiller).unwrap();
    assert_eq!(sent, 0);
    assert!(keys(peer.service(), id).is_empty());
    assert_eq!(
        service.remote_region_health("away"),
        Some(RegionHealth::Recovering)
    );
    assert!(dirty.iter().any(|delta| delta.key == b"seed"));
    assert_eq!(service.sync_cross_region_once(), 1);
    assert_eq!(keys(peer.service(), id), [b"a".as_slice(), b"b", b"seed"]);
    assert_eq!(
        service.remote_region_health("away"),
        Some(RegionHealth::Healthy)
    );
}

#[test]
fn snapshot_before_an_ordinary_add_accepts_the_create_index() {
    let (_nodes, leader, service) = super::abandoned::publisher_cluster();
    let (server, mut client) = serve_without_reaper(service);
    let id = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "export",
            "ordinary",
        ))
        .unwrap()
        .object_id;
    let index = leader.applied_index();
    let term = leader.leader_term();
    let svc = server.service().clone();
    let (at_add, captured) = mpsc::channel();
    let node = leader.clone();
    BEFORE_ADD.set(Some(Box::new(move || {
        at_add
            .send((node.applied_index(), svc.encode_snapshot(index, term)))
            .unwrap();
    })));
    let added = super::abandoned::dispatch_add(server.service(), id);
    let (at_apply, image) = captured.recv_timeout(WAIT).unwrap();
    let replay = image.map(|bytes| replay_counter(bytes, server.service().log().as_ref(), id));
    assert_eq!(
        (
            index,
            at_apply,
            added.unwrap(),
            client.counter_get(id, false).unwrap()
        ),
        (2, 3, 7, 7)
    );
    assert!(matches!(replay, Ok((1, 7))), "{replay:?}");
}

#[test]
fn restoring_before_a_late_add_allows_its_old_label_again() {
    let (nodes, leader, service) = super::abandoned::publisher_cluster();
    let (server, mut client) = serve_without_reaper(service);
    let service = server.service();
    let id = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "export",
            "restore",
        ))
        .unwrap()
        .object_id;
    let index = leader.applied_index();
    let term = leader.leader_term();
    let before = service.encode_snapshot(index, term).unwrap();
    for n in &nodes {
        if !Arc::ptr_eq(n, &leader) {
            n.set_partitioned(true);
        }
    }
    let write = client.counter_add(id, 7, true);
    for n in &nodes {
        n.set_partitioned(false);
    }
    assert!(matches!(write, Err(DataError::Timeout(_))), "{write:?}");
    assert!(super::abandoned::wait_for(|| nodes
        .iter()
        .all(|n| n.applied_index() == index + 1)));
    service.tick_reaper();
    assert_eq!(client.counter_get(id, false).unwrap(), 7);
    assert_eq!(service.restore_snapshot(&before).unwrap(), (index, term));
    let image = service.encode_snapshot(index, term);
    let replay = image.map(|bytes| replay_counter(bytes, service.log().as_ref(), id));
    assert_eq!(index, 2);
    assert!(matches!(replay, Ok((1, 7))), "{replay:?}");
}

fn capture_across_recovery(separate_thread: bool) {
    use super::abandoned::{publisher_cluster, wait_for};
    let (nodes, leader, service) = publisher_cluster();
    let (server, mut client) = serve_without_reaper(service);
    let service = server.service();
    let id = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "export",
            "recovered",
        ))
        .unwrap()
        .object_id;
    let index = leader.applied_index();
    let term = leader.leader_term();
    for n in nodes.iter().filter(|n| !Arc::ptr_eq(n, &leader)) {
        n.set_partitioned(true);
    }
    let answer = client.counter_add(id, 7, true);
    for n in &nodes {
        n.set_partitioned(false);
    }
    assert!(matches!(answer, Err(DataError::Timeout(_))), "{answer:?}");
    assert_eq!(index, 2);
    assert!(wait_for(|| nodes.iter().all(|n| n.applied_index() == 3)));
    service.tick_reaper();
    assert_eq!(client.counter_get(id, false).unwrap(), 7);

    let (capture, recovered) = if separate_thread {
        let (hook, frozen, release) = pause();
        thread::scope(|scope| {
            let capture = scope.spawn(move || {
                AFTER_CAPTURE_ENTRY.set(Some(hook));
                service.encode_snapshot(index, term)
            });
            let entered = frozen.recv_timeout(WAIT);
            let recovered = service.recover_leadership();
            let _ = release.send(());
            let result = capture.join().unwrap();
            entered.unwrap();
            (result, recovered)
        })
    } else {
        let (tx, rx) = mpsc::channel();
        let svc = service.clone();
        AFTER_CAPTURE_ENTRY.set(Some(Box::new(move || {
            tx.send(svc.recover_leadership()).unwrap();
        })));
        (
            service.encode_snapshot(index, term),
            rx.recv_timeout(WAIT).unwrap(),
        )
    };
    assert_eq!((recovered.unwrap(), leader.leader_term()), (3, term));
    let log = service.log().as_ref();
    let crossed = capture.map(|bytes| replay_counter(bytes, log, id));
    let fresh = service
        .encode_snapshot(leader.applied_index(), term)
        .unwrap();
    client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "export",
            "suffix",
        ))
        .unwrap();
    assert_eq!(replay_counter(fresh, log, id), (1, 7));
    assert!(
        matches!(&crossed, Err(DataError::Timeout(msg)) if msg == "a parked apply or a restore overlapped the snapshot capture"),
        "{crossed:?}"
    );
}

#[test]
fn capture_over_same_thread_recovery_refuses_the_old_bodies() {
    capture_across_recovery(false);
}

#[test]
fn capture_over_other_thread_recovery_refuses_the_old_bodies() {
    capture_across_recovery(true);
}

#[test]
fn dirty_collection_over_restore_still_delivers_its_delta() {
    let (peer, peer_id) = peer();
    let mut src = Source::new(&peer.bound_addr().to_string());
    src.client
        .dict_put(src.dict, &[("seed", "S")], true)
        .unwrap();
    let service = src.server.service();
    let image = src.capture().unwrap();
    let index = src.nodes[src.leader].applied_index();
    let svc = service.clone();
    AFTER_COLLECT.set(Some(Box::new(move || {
        assert_eq!(svc.restore_snapshot(&image).unwrap().0, index);
    })));
    let first = service.sync_cross_region_once();
    let restored = src.client.dict_get(src.dict, &["seed"], false).unwrap();
    assert_eq!(restored[0].as_ref().unwrap().value, b"S");
    let mut reader = DataClient::connect(peer.bound_addr()).unwrap();
    reader.set_timeouts(Some(WAIT), Some(WAIT)).unwrap();
    let read = |reader: &mut DataClient| {
        reader
            .dict_get(peer_id, &["seed"], false)
            .unwrap()
            .pop()
            .unwrap()
            .map(|item| item.value)
    };
    let before = read(&mut reader);
    let second = service.sync_cross_region_once();
    let after = read(&mut reader);
    assert_eq!(service.log().last_index(), index);
    assert_eq!(
        (first, before, second, after),
        (1, Some(b"S".to_vec()), 0, Some(b"S".to_vec()))
    );
}
