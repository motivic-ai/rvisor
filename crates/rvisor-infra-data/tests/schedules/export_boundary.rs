//! Export boundaries on the serving copy during foreground durable applies (#2301).
use super::abandoned::{serve_without_reaper, three_voters};
use super::parked_export::{
    AFTER_CAPTURE_ENTRY, AFTER_COLLECT, AFTER_EXPIRY, DURING_UNWIND, PANIC_AFTER_KEY, pause,
};
use super::*;
use crate::{DataClient, DataServerHandle, ManualClock};
use std::thread;

const WAIT: Duration = Duration::from_secs(8);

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

fn dispatch_queue_put(svc: &DataService, id: u64, items: &[&[u8]]) -> Result<(), DataError> {
    let mut req = BinWriter::new();
    req.write_u64(id);
    req.write_u64(0);
    req.write_u32(items.len() as u32);
    for item in items {
        req.write_bytes(item);
    }
    let mut out = BinWriter::new();
    svc.dispatch_frame(Opcode::QueuePut, FLAG_DURABLE, 1, req.into_vec(), &mut out)
        .0
}

fn dispatch_dict_put(
    svc: &DataService,
    id: u64,
    pairs: &[(&[u8], &[u8])],
) -> Result<(), DataError> {
    let mut req = BinWriter::new();
    req.write_u64(id);
    req.write_u32(pairs.len() as u32);
    for (k, v) in pairs {
        req.write_bytes(k);
        req.write_bytes(v);
    }
    let mut out = BinWriter::new();
    svc.dispatch_frame(Opcode::DictPut, FLAG_DURABLE, 1, req.into_vec(), &mut out)
        .0
}

fn refused_in_flight<T>(result: &Result<T, DataError>) -> bool {
    matches!(result, Err(DataError::Timeout(msg)) if msg.contains("in-flight apply"))
}

#[test]
fn foreground_queue_expiry_and_put_refuses_snapshot_between_steps() {
    let (nodes, leader) = three_voters();
    let clock = Arc::new(ManualClock::new(1000));
    let log =
        RaftDataLog::new(nodes[leader].clone()).with_proposal_timeout(Duration::from_millis(250));
    let svc = DataService::with_raft_log(
        DataServiceConfig::default(),
        Arc::new(log),
        Arc::new(MemoryStore::new()),
        clock.clone(),
    )
    .unwrap();
    let (server, mut client) = serve_without_reaper(svc);
    let q = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, "export", "q"))
        .unwrap()
        .object_id;
    client
        .queue_put_batch_with_max_wait(q, &["expired"], 15, true)
        .unwrap();
    clock.advance_ms(20);
    let entry = server.service().lookup_object_unchecked(q).unwrap();
    let PrimitiveBody::Queue(queue) = &entry.body else {
        unreachable!()
    };
    assert_eq!(queue.stats(clock.now_unix_ms()).total_expired, 1);

    let (hook, at_cut, release) = pause();
    let service = server.service().clone();
    let writer = thread::spawn(move || {
        AFTER_EXPIRY.set(Some(hook));
        dispatch_queue_put(&service, q, &[b"replacement"])
    });
    at_cut.recv_timeout(WAIT).unwrap();

    // Between the expiry step and the replacement put, the live queue holds only the expiry.
    let mid = queue.stats(clock.now_unix_ms());
    assert_eq!((mid.queued, mid.total_expired), (0, 1));

    let node = &nodes[leader];
    let capture = server
        .service()
        .encode_snapshot(node.applied_index(), node.leader_term());
    release.send(()).unwrap();
    writer.join().unwrap().unwrap();

    assert!(
        refused_in_flight(&capture),
        "expected snapshot deferral during foreground two-step apply, got {capture:?}"
    );

    let completed = server
        .service()
        .encode_snapshot(node.applied_index(), node.leader_term())
        .unwrap();
    let restored = DataService::in_memory();
    restored.restore_snapshot(&completed).unwrap();
    let restored_entry = restored.lookup_object_unchecked(q).unwrap();
    let PrimitiveBody::Queue(restored_queue) = &restored_entry.body else {
        unreachable!()
    };
    let end = restored_queue.stats(clock.now_unix_ms());
    assert_eq!((end.queued, end.total_expired), (1, 1));
}

#[test]
fn snapshot_overlapped_by_foreground_apply_is_refused() {
    let (nodes, leader) = three_voters();
    let clock = Arc::new(ManualClock::new(1000));
    let log =
        RaftDataLog::new(nodes[leader].clone()).with_proposal_timeout(Duration::from_millis(250));
    let svc = DataService::with_raft_log(
        DataServiceConfig::default(),
        Arc::new(log),
        Arc::new(MemoryStore::new()),
        clock,
    )
    .unwrap();
    let (server, mut client) = serve_without_reaper(svc);
    let dict = client.create_or_open(&dict_req()).unwrap().object_id;
    let mut counter_req = CreateOrOpenReq::named(ObjectKind::Counter, "export", "other");
    counter_req.durable_default = true;
    let counter = client.create_or_open(&counter_req).unwrap().object_id;

    let (hook, at_cut, release) = pause();
    let service = server.service().clone();
    let node = &nodes[leader];
    let (idx, term) = (node.applied_index(), node.leader_term());
    let capture = thread::spawn(move || {
        AFTER_CAPTURE_ENTRY.set(Some(hook));
        service.capture_frozen_snapshot(idx, term)?.encode()
    });
    at_cut.recv_timeout(WAIT).unwrap();

    // Mutate both objects so whichever entry was captured before the pause has its apply mark moved.
    client.dict_put(dict, &[("a", "A")], true).unwrap();
    client.counter_add(counter, 1, true).unwrap();

    release.send(()).unwrap();
    let result = capture.join().unwrap();
    assert!(
        refused_in_flight(&result),
        "expected snapshot deferral when foreground apply overlapped capture, got {result:?}"
    );

    let clean = server
        .service()
        .encode_snapshot(node.applied_index(), node.leader_term())
        .unwrap();
    let restored = DataService::in_memory();
    restored.restore_snapshot(&clean).unwrap();
    assert_eq!(keys(&restored, dict), [b"a"]);
}

#[test]
fn regional_collection_overlapped_by_foreground_apply_keeps_dirty_keys() {
    let (peer, peer_id) = peer();
    let mut cfg = DataServiceConfig::default();
    cfg.remote_regions
        .insert("away".into(), peer.bound_addr().to_string());
    let svc = DataService::open(
        cfg,
        Arc::new(LocalWalDataLog::in_memory()),
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(1000)),
    )
    .unwrap();
    let (server, mut client) = serve_without_reaper(svc);
    let dict = client.create_or_open(&dict_req()).unwrap().object_id;
    client.dict_put(dict, &[("seed", "S")], true).unwrap();

    let (hook, at_cut, release) = pause();
    let service = server.service().clone();
    let sync = thread::spawn(move || {
        AFTER_COLLECT.set(Some(hook));
        service.sync_cross_region_once()
    });
    at_cut.recv_timeout(WAIT).unwrap();

    client.dict_put(dict, &[("later", "L")], true).unwrap();
    release.send(()).unwrap();
    let sent = sync.join().unwrap();
    let before = keys(peer.service(), peer_id);

    assert_eq!((sent, before), (0, vec![]));
    assert_eq!(server.service().sync_cross_region_once(), 1);
    assert_eq!(
        keys(peer.service(), peer_id),
        [b"later".as_slice(), b"seed"]
    );
}

#[cfg(unix)]
#[test]
fn foreground_dict_unwind_refuses_snapshot_and_regional_export_until_abort() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Child, Command};
    const CHILD: &str = "RVISOR_TEST_FOREGROUND_UNWIND_PEER";

    if let Ok(addr) = std::env::var(CHILD) {
        let mut peer_client = DataClient::connect_str(&addr).unwrap();
        peer_client.set_timeouts(Some(WAIT), Some(WAIT)).unwrap();
        let peer_id = peer_client.create_or_open(&dict_req()).unwrap().object_id;

        let (nodes, leader) = three_voters();
        let clock = Arc::new(ManualClock::new(1000));
        let log = RaftDataLog::new(nodes[leader].clone())
            .with_proposal_timeout(Duration::from_millis(250));
        let mut cfg = DataServiceConfig::default();
        cfg.remote_regions.insert("away".into(), addr.clone());
        let svc =
            DataService::with_raft_log(cfg, Arc::new(log), Arc::new(MemoryStore::new()), clock)
                .unwrap();
        let (server, mut client) = serve_without_reaper(svc);
        let dict = client.create_or_open(&dict_req()).unwrap().object_id;
        let mut other_req = CreateOrOpenReq::named(ObjectKind::Counter, "export", "other");
        other_req.durable_default = true;
        client.create_or_open(&other_req).unwrap();

        let (cap_hook, cap_at_cut, release_capture) = pause();
        let cap_svc = server.service().clone();
        let node = &nodes[leader];
        let (idx, term) = (node.applied_index(), node.leader_term());
        let across_capture = thread::spawn(move || {
            AFTER_CAPTURE_ENTRY.set(Some(cap_hook));
            cap_svc.capture_frozen_snapshot(idx, term)?.encode()
        });
        cap_at_cut.recv_timeout(WAIT).unwrap();

        let (unwind_hook, in_unwind, release_unwind) = pause();
        let writer_svc = server.service().clone();
        let writer = thread::spawn(move || {
            DURING_UNWIND.set(Some(unwind_hook));
            PANIC_AFTER_KEY.set(true);
            dispatch_dict_put(&writer_svc, dict, &[(b"a", b"A"), (b"b", b"B")])
        });
        in_unwind.recv_timeout(WAIT).unwrap();

        // Dict write lock has been released during unwind with only key `a` inserted.
        assert_eq!(keys(server.service(), dict), [b"a"]);
        release_capture.send(()).unwrap();
        let across = across_capture.join().unwrap();
        let during = server
            .service()
            .encode_snapshot(node.applied_index(), node.leader_term());
        let sent_steady = server.service().sync_cross_region_once();
        server
            .service()
            .set_remote_region_health("away", RegionHealth::Recovering);
        let sent_recovering = server.service().sync_cross_region_once();
        let recovering_health = server.service().remote_region_health("away");
        let peer_vals = peer_client.dict_get(peer_id, &["a", "b"], false).unwrap();
        eprintln!(
            "across={across:?} during={during:?} sent_steady={sent_steady} sent_recovering={sent_recovering} health={recovering_health:?} peer={peer_vals:?}"
        );
        if refused_in_flight(&across)
            && refused_in_flight(&during)
            && sent_steady == 0
            && sent_recovering == 0
            && recovering_health == Some(RegionHealth::Recovering)
            && peer_vals == [None, None]
        {
            std::fs::write("observed", []).unwrap();
        }
        release_unwind.send(()).unwrap();
        let _ = writer.join();
        panic!("foreground writer returned after its apply panicked");
    }

    struct Reap(Child);
    impl Drop for Reap {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let dir = super::tests::fresh_dir("export-boundary");
    let (peer, peer_id) = peer();
    let addr = peer.bound_addr().to_string();
    let stderr = dir.path().join("stderr");
    let mut child = Reap(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "service::export_boundary::foreground_dict_unwind_refuses_snapshot_and_regional_export_until_abort",
                "--nocapture",
            ])
            .current_dir(dir.path())
            .env(CHILD, &addr)
            .env("RUST_BACKTRACE", "0")
            .stderr(std::fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(35);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "foreground unwind child timed out"
        );
        thread::sleep(Duration::from_millis(10));
    };
    let diagnostic = std::fs::read_to_string(stderr).unwrap();
    assert_eq!(status.signal(), Some(6), "{status}: {diagnostic}");
    assert!(
        diagnostic.contains("durable apply panicked for object"),
        "{diagnostic}"
    );
    assert!(
        dir.path().join("observed").is_file() && keys(peer.service(), peer_id).is_empty(),
        "{diagnostic}"
    );
}
