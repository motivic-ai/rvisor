//! Export boundaries on the serving copy while a timed-out Raft write resolves.
use super::abandoned::{serve_without_reaper, three_voters};
use super::*;
use crate::{DataClient, DataServerHandle, ManualClock};
use std::cell::Cell;
use std::sync::mpsc;
use std::thread;

type Hook = Box<dyn FnOnce() + Send>;
thread_local! {
    pub(super) static AFTER_CAPTURE_ENTRY: Cell<Option<Hook>> = const { Cell::new(None) };
    pub(super) static AFTER_COLLECT: Cell<Option<Hook>> = const { Cell::new(None) };
    pub(super) static AFTER_EXPIRY: Cell<Option<Hook>> = const { Cell::new(None) };
    pub(crate) static PANIC_AFTER_KEY: Cell<bool> = const { Cell::new(false) };
    static DURING_UNWIND: Cell<Option<Hook>> = const { Cell::new(None) };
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

fn pause() -> (Hook, mpsc::Receiver<()>, mpsc::Sender<()>) {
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
    let mut keys = dict.keys(b"", 0, 10).keys;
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

    fn reconnect(&self, target: u64) {
        self.partition(false);
        let until = Instant::now() + WAIT;
        while self.nodes.iter().any(|n| n.applied_index() < target) {
            assert!(Instant::now() < until, "late write did not commit");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn late_pair(&mut self) {
        let target = self.nodes[self.leader].applied_index() + 1;
        self.partition(true);
        assert!(matches!(
            self.client
                .dict_put(self.dict, &[("a", "A"), ("b", "B")], true),
            Err(DataError::Timeout(_))
        ));
        self.reconnect(target);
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
    registry.parked_apply_finished();
    assert_eq!(registry.parked_apply_mark(), None);
    registry.parked_apply_finished();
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
    assert_eq!(queue.stats(src.clock.now_ms()).total_expired, 1);
    let target = src.nodes[src.leader].applied_index() + 1;
    src.partition(true);
    assert!(matches!(
        src.client.queue_put_batch(q, &["replacement"], true),
        Err(DataError::Timeout(_))
    ));
    src.reconnect(target);
    let service = src.server.service().clone();
    let term = src.nodes[src.leader].leader_term();
    let (tx, rx) = mpsc::channel();
    AFTER_EXPIRY.set(Some(Box::new(move || {
        tx.send(service.encode_snapshot(target, term)).unwrap();
    })));
    src.server.service().tick_reaper();
    let capture = rx.recv_timeout(WAIT).unwrap();
    let end = queue.stats(src.clock.now_ms());
    assert_eq!((end.queued, end.total_expired), (1, 1));
    if let Ok(bytes) = &capture {
        let restored = DataService::in_memory();
        let (idx, _) = restored.restore_snapshot(bytes).unwrap();
        let entry = restored.lookup_object_unchecked(q).unwrap();
        let PrimitiveBody::Queue(queue) = &entry.body else {
            unreachable!()
        };
        let stats = queue.stats(src.clock.now_ms());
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
    let stderr = dir.0.join("stderr");
    let mut child = Reap(Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "service::parked_export::resolver_unwind_refuses_both_snapshots_and_regional_export_until_abort", "--nocapture"])
        .current_dir(&dir.0).env(CHILD, &addr).env("RUST_BACKTRACE","0")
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
        dir.0.join("wal"),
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
        dir.0.join("observed").is_file() && before.is_empty(),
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
    src.reconnect(target);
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
    let stats = queue.stats(src.clock.now_ms());
    assert_eq!((stats.queued, stats.total_acked), (0, 1));
    assert_eq!(src.server.service().sync_cross_region_once(), 1);
    assert_eq!(keys(peer.service(), peer_id), [b"a"]);
}
