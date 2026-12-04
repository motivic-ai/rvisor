use super::*;
use std::sync::mpsc;
use std::thread;

const NS: &str = "publication";
const WAIT: Duration = Duration::from_secs(3);

type Hook = Box<dyn FnOnce()>;
type Cut = &'static std::thread::LocalKey<std::cell::Cell<Option<Hook>>>;

// Release and reap even if setup of a second concurrent request fails.
struct Paused<T> {
    release: mpsc::Sender<()>,
    task: Option<thread::JoinHandle<T>>,
}

impl<T: Send + 'static> Paused<T> {
    fn at(cut: Cut, run: impl FnOnce() -> T + Send + 'static) -> Self {
        let (hook, entered, release) = super::super::parked_export::pause();
        let task = thread::spawn(move || {
            cut.set(Some(hook));
            run()
        });
        let pause = Self {
            release,
            task: Some(task),
        };
        entered
            .recv_timeout(WAIT)
            .expect("request missed its pause");
        pause
    }

    fn finish(mut self) -> T {
        let _ = self.release.send(());
        self.task.take().unwrap().join().unwrap()
    }
}

impl<T> Drop for Paused<T> {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            let _ = self.release.send(());
            let _ = task.join();
        }
    }
}

fn named(kind: ObjectKind, name: &str) -> CreateOrOpenReq {
    CreateOrOpenReq::named(kind, NS, name)
}

fn publisher(
    svc: &Arc<DataService>,
    cut: Cut,
    req: CreateOrOpenReq,
) -> Paused<Result<CreateOrOpenResp, DataError>> {
    let svc = svc.clone();
    Paused::at(cut, move || svc.create_or_open_internal(req))
}

fn follower(node: &Voter) -> (crate::DataServerHandle, crate::DataClient) {
    serve_without_reaper(
        DataService::from_raft_node(
            DataServiceConfig::default(),
            node.clone(),
            HashMap::new(),
            Arc::new(MemoryStore::new()),
            Arc::new(crate::ManualClock::new(1000)),
        )
        .unwrap(),
    )
}

fn delta(kind: ObjectKind, value: u64) -> (Opcode, u8, Vec<u8>) {
    let mut rows = BinWriter::new();
    rows.write_u32(1);
    let (op, cmd) = match kind {
        ObjectKind::Counter => {
            rows.write_u32(9);
            rows.write_u64(value);
            rows.write_u64(0);
            (Opcode::SyncCounterDelta, WAL_CMD_COUNTER_MERGE_DELTA)
        }
        ObjectKind::Dict => {
            rows.write_bytes(b"k");
            rows.write_u8(0);
            rows.write_u64(value);
            rows.write_u32(1);
            rows.write_u32(9);
            rows.write_bytes(b"foreign");
            (Opcode::SyncDictDelta, WAL_CMD_DICT_MERGE_DELTA)
        }
        _ => unreachable!(),
    };
    (op, cmd, rows.into_vec())
}

fn sync(svc: &DataService, kind: ObjectKind, name: &str, value: u64) -> Result<i64, DataError> {
    let (op, _, rows) = delta(kind, value);
    let mut body = BinWriter::new();
    body.write_str(NS);
    body.write_str(name);
    body.write_u32(9);
    let mut request = body.into_vec();
    request.extend(rows);
    let mut out = BinWriter::new();
    svc.dispatch_frame(op, 0, 1, request, &mut out).0?;
    let mut reply = BinReader::new(out.as_slice());
    if kind == ObjectKind::Counter {
        reply.read_i64()
    } else {
        reply.read_u32().map(i64::from)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SyncValue {
    Counter(i64),
    Dict(Option<Vec<u8>>),
}

fn read_value(
    c: &mut crate::DataClient,
    kind: ObjectKind,
    id: u64,
) -> Result<SyncValue, DataError> {
    if kind == ObjectKind::Counter {
        c.counter_get(id, false).map(SyncValue::Counter)
    } else {
        c.dict_get(id, &["k"], false)
            .map(|mut entries| SyncValue::Dict(entries.pop().unwrap().map(|v| v.value)))
    }
}

fn sync_over_recovery(kind: ObjectKind, replacement_name: &'static str, isolate: bool) {
    let (home, _) = serve_without_reaper(DataService::in_memory());
    let (nodes, i) = three_voters();
    let leader = &nodes[i];
    let cfg = DataServiceConfig {
        region_name: "away".into(),
        remote_regions: [("local".into(), home.bound_addr().to_string())].into(),
        ..Default::default()
    };
    let away = DataService::with_raft_log(
        cfg,
        Arc::new(
            RaftDataLog::from_node(leader.clone())
                .with_proposal_timeout(Duration::from_millis(500)),
        ),
        Arc::new(MemoryStore::new()),
        Arc::new(crate::ManualClock::new(1000)),
    )
    .unwrap();
    let (server, mut c) = serve_without_reaper(away);
    let mut followers: Vec<_> = nodes
        .iter()
        .filter(|n| !Arc::ptr_eq(n, leader))
        .map(follower)
        .collect();
    let svc = server.service();
    let mut alias = named(kind, "elsewhere");
    alias.consistency = Consistency::Global;
    alias.home_region = "local".into();
    let old_id = c.create_or_open(&alias).unwrap().object_id;
    let before = leader.last_index();
    let term = leader.leader_term();
    let writer = svc.clone();
    let syncing = Paused::at(&AFTER_SYNC_OPEN, move || {
        sync(&writer, kind, "elsewhere", 7)
    });
    svc.recover_leadership().unwrap();
    let publishing = publisher(svc, &AFTER_CATALOG_INSERT, named(kind, replacement_name));
    if isolate {
        partition_followers(&nodes, leader, true);
    }
    let reply = syncing.finish();
    partition_followers(&nodes, leader, false);
    // A timed-out CREATE on the previous head can now commit before the publisher resumes.
    if isolate && matches!(reply, Err(DataError::Timeout(_))) {
        let until = Instant::now() + Duration::from_millis(700);
        while nodes.iter().any(|n| n.applied_index() == before) && Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
    }
    let tail = leader.last_index();
    let handles: Vec<_> = followers
        .iter_mut()
        .map(|(_, observer)| {
            observer
                .open_object_with_flags(NS, replacement_name, Some(kind), FLAG_STALE_OK)
                .map(|r| r.object_id)
                .map_err(|e| e.status_code())
        })
        .collect();
    let handle = handles[0];
    let delete = if isolate {
        handle.ok().map(|id| c.delete_object(id))
    } else {
        None
    };
    let after_delete = leader.last_index();
    let published = publishing.finish().map(|r| (r.object_id, r.created));
    let published_id = published.as_ref().map(|&(id, _)| id).unwrap_or(0);
    let live = read_value(&mut c, kind, published_id);
    let restored = svc.recover_leadership().unwrap();
    let replay = read_value(&mut c, kind, published_id);
    assert!(
        if isolate {
            matches!(&reply, Err(DataError::Timeout(msg)) if msg == "raft operation timed out")
        } else {
            matches!(&reply, Err(DataError::InvalidArgument(msg)) if msg == &format!("Sync{kind:?}Delta cannot target a Consistency::Global {kind:?}"))
        },
        "sync={reply:?}, index={before}->{tail}, follower={handle:?}, delete={delete:?} at {after_delete}, publisher={published:?}, live={live:?}, replay={replay:?} at {restored}"
    );
    assert_eq!(handles, [Err(crate::StatusCode::NotFound); 2]);
    assert!(delete.is_none());
    assert_eq!(
        (old_id, before, tail, after_delete, restored),
        (crate::service::REMOTE_ALIAS_ID_BASE, 1, 1, 1, 2)
    );
    assert_eq!(published.unwrap(), (1, true));
    let empty = if kind == ObjectKind::Counter {
        SyncValue::Counter(0)
    } else {
        SyncValue::Dict(None)
    };
    assert_eq!(live.unwrap(), empty);
    assert_eq!(replay.unwrap(), empty);
    assert!(matches!(
        read_value(&mut c, kind, old_id),
        Err(DataError::NotFound(_))
    ));
    assert_eq!(leader.leader_term(), term);
}

#[test]
fn counter_sync_keeps_the_entry_opened_before_recovery() {
    sync_over_recovery(ObjectKind::Counter, "replacement", false);
}

#[test]
fn dict_sync_keeps_the_entry_opened_before_recovery() {
    sync_over_recovery(ObjectKind::Dict, "replacement", false);
}

#[test]
fn sync_cannot_publish_a_successive_object_of_the_same_name() {
    sync_over_recovery(ObjectKind::Counter, "elsewhere", false);
}

#[test]
fn isolated_sync_cannot_issue_a_followers_delete_handle() {
    sync_over_recovery(ObjectKind::Counter, "replacement", true);
}

#[test]
fn ordinary_named_sync_keeps_the_create_and_merge_payloads() {
    let (_nodes, leader, svc) = publisher_cluster();
    let (server, mut c) = serve_without_reaper(svc);
    let svc = server.service();
    for (kind, name) in [(ObjectKind::Dict, "dict"), (ObjectKind::Counter, "counter")] {
        let start = leader.last_index();
        let mut expected = Vec::new();
        for value in [7, 8] {
            let answer = sync(svc, kind, name, value).unwrap();
            assert_eq!(
                answer,
                if kind == ObjectKind::Counter {
                    value as i64
                } else {
                    1
                }
            );
            let id = c.open_object(NS, name, Some(kind)).unwrap().object_id;
            if value == 7 {
                let mut req = named(kind, name);
                req.home_region = DataServiceConfig::default().region_name;
                let mut create = BinWriter::new();
                let expected_read_token = if kind == ObjectKind::Dict {
                    let epoch = c
                        .dict_changes(id, 0, b"", 0, 0, false)
                        .expect("read dict epoch")
                        .epoch;
                    assert_ne!(epoch, 0);
                    u128::from(epoch)
                } else {
                    0
                };
                encode_wal_create_object(&mut create, id, &req, expected_read_token, 0, None);
                expected.push(create.into_vec());
            }
            let (_, cmd, rows) = delta(kind, value);
            let mut record = vec![cmd];
            record.extend(id.to_le_bytes());
            record.extend(rows);
            expected.push(record);
            let actual: Vec<_> = svc
                .log()
                .replay_from(start + 1)
                .unwrap()
                .into_iter()
                .map(|e| e.payload)
                .collect();
            assert_eq!(actual, expected);
            assert_eq!(leader.last_index(), start + expected.len() as u64);
        }
    }
}

fn grant_for(id: u64) -> JobGrant {
    use rvisor_protocol::{Attempt, DataGrant, DataGrantEntry, JobId, PlacementEpoch};
    JobGrant::new(DataGrant {
        kid: 1,
        job_id: JobId::new(0, 1),
        incarnation: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        worker_id: 1,
        not_after_unix_ms: u64::MAX,
        ephemeral_kinds: 0,
        audience: "data".into(),
        namespace: NS.into(),
        holder: "spiffe://test/worker".into(),
        entries: vec![DataGrantEntry::new(id, ObjectKind::Counter as u8, 1)],
    })
}

fn open(svc: &DataService, name: &str, grant: Option<JobGrant>) -> Result<u64, DataError> {
    let mut req = BinWriter::new();
    req.write_str(NS);
    req.write_str(name);
    req.write_u8(ObjectKind::Counter as u8);
    let mut out = BinWriter::new();
    svc.dispatch_frame_for_caller(
        0,
        grant.as_ref().map_or(Caller::None, Caller::Job),
        Opcode::OpenObject,
        0,
        1,
        req.into_vec(),
        &mut out,
    )
    .0?;
    Ok(CreateOrOpenResp::decode(&mut BinReader::new(out.as_slice()))?.object_id)
}

#[test]
fn open_and_named_grant_wait_for_the_follower_issued_handle() {
    let (nodes, leader, mut svc) = publisher_cluster();
    svc.cfg.time_durable_writes = true;
    let (server, mut client) = serve_without_reaper(svc);
    let (_follower, mut observer) =
        follower(nodes.iter().find(|n| !Arc::ptr_eq(n, &leader)).unwrap());
    let svc = server.service();
    let publishing = publisher(
        svc,
        &AFTER_CREATE_COMMIT,
        named(ObjectKind::Counter, "counter"),
    );
    assert!(wait_for(|| nodes.iter().all(|n| n.applied_index() == 2)));
    let id = observer
        .open_object_with_flags(NS, "counter", None, FLAG_STALE_OK)
        .unwrap()
        .object_id;
    let waits = svc.durable_timing().gate_waits;
    thread::scope(|scope| {
        let (seen, waits_on) = mpsc::channel();
        let start_open = |grant| {
            let seen = seen.clone();
            scope.spawn(move || {
                READ_WAIT.set(Some(seen));
                open(svc, "counter", grant)
            })
        };
        let before = {
            let seen = seen.clone();
            scope.spawn(move || {
                READ_WAIT.set(Some(seen));
                let mut body = BinWriter::new();
                body.write_u64(id);
                let mut out = BinWriter::new();
                svc.dispatch_frame(Opcode::CounterGet, 0, 1, body.into_vec(), &mut out)
                    .0?;
                BinReader::new(out.as_slice()).read_i64()
            })
        };
        let plain = start_open(None);
        let allowed = start_open(Some(grant_for(id)));
        let denied = start_open(Some(grant_for(id + 1)));
        let until = Instant::now() + Duration::from_millis(250);
        let first = waits_on.recv_timeout(until.saturating_duration_since(Instant::now()));
        let second = waits_on.recv_timeout(until.saturating_duration_since(Instant::now()));
        let third = waits_on.recv_timeout(until.saturating_duration_since(Instant::now()));
        while !denied.is_finished() && Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
        let waiting = first == Ok(id)
            && second == Ok(id)
            && third == Ok(id)
            && !before.is_finished()
            && !plain.is_finished()
            && !allowed.is_finished()
            && svc.durable_timing().gate_waits == waits;
        let prompt = denied.is_finished();
        let published = publishing.finish();
        let (before, plain, allowed, denied) = (
            before.join().unwrap(),
            plain.join().unwrap(),
            allowed.join().unwrap(),
            denied.join().unwrap(),
        );
        let after = client.counter_get(id, false);
        assert!(
            waiting && prompt,
            "waiting={waiting} prompt={prompt}, OPEN={plain:?}, grants={allowed:?}/{denied:?}, GET={before:?}/{after:?}"
        );
        assert_eq!((plain.unwrap(), allowed.unwrap()), (id, id));
        assert!(matches!(denied, Err(DataError::NotFound(_))));
        let p = published.unwrap();
        assert_eq!(
            (before.unwrap(), after.unwrap(), p.object_id, p.created),
            (0, 0, id, true)
        );
    });
    assert_eq!(svc.recover_leadership().unwrap(), 2);
    assert_eq!(open(svc, "counter", None).unwrap(), id);
    assert_eq!(leader.last_index(), 2);
}

#[derive(Clone, Copy, Debug)]
enum Listing {
    List,
    Scan,
}

#[derive(Debug, PartialEq)]
struct Page {
    names: Vec<String>,
    cursor: String,
    done: bool,
}

impl Listing {
    fn read(self, svc: &DataService, after: Option<&str>, limit: u32) -> Result<Page, DataError> {
        let mut req = BinWriter::new();
        req.write_str(NS);
        req.write_u8(ObjectKind::Counter as u8);
        let scanning = matches!(self, Self::Scan);
        let op = if scanning {
            req.write_str("");
            req.write_opt_str(after);
            req.write_u32(limit);
            Opcode::ObjectScan
        } else {
            Opcode::ListObjects
        };
        let mut out = BinWriter::new();
        super::super::tests::CHECK_SCAN_HOLDS.set(scanning);
        let reply = svc.dispatch_frame(op, 0, 1, req.into_vec(), &mut out).0;
        super::super::tests::CHECK_SCAN_HOLDS.set(false);
        reply?;
        let mut r = BinReader::new(out.as_slice());
        let done = !scanning || r.read_bool_u8("done")?;
        let cursor = if scanning {
            r.read_string()?
        } else {
            String::new()
        };
        let mut names = Vec::new();
        for _ in 0..r.read_u32()? {
            r.read_u64()?;
            r.read_u8()?;
            r.read_u8()?;
            if !scanning {
                r.read_u8()?;
                r.read_string()?;
            }
            names.push(r.read_string()?);
            if scanning {
                r.read_u64()?;
            }
        }
        r.finish()?;
        Ok(Page {
            names,
            cursor,
            done,
        })
    }

    fn start(
        self,
        svc: &Arc<DataService>,
        after: Option<&'static str>,
        limit: u32,
    ) -> (
        mpsc::Receiver<u64>,
        thread::JoinHandle<Result<Page, DataError>>,
    ) {
        let svc = svc.clone();
        let (tx, rx) = mpsc::channel();
        let task = thread::spawn(move || {
            READ_WAIT.set(Some(tx));
            self.read(&svc, after, limit)
        });
        (rx, task)
    }
}

fn unrelated_create(
    svc: &Arc<DataService>,
) -> thread::JoinHandle<Result<CreateOrOpenResp, DataError>> {
    let svc = svc.clone();
    thread::spawn(move || {
        svc.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Dict, "other", "writer"))
    })
}

fn finishes_within<T>(task: &thread::JoinHandle<T>, budget: Duration) -> bool {
    let until = Instant::now() + budget;
    while !task.is_finished() && Instant::now() < until {
        thread::sleep(Duration::from_millis(1));
    }
    task.is_finished()
}

fn read_during_commit(svc: &Arc<DataService>, client: &mut crate::DataClient) {
    let before = svc.log().last_index();
    let publishing = publisher(
        svc,
        &AFTER_CREATE_COMMIT,
        named(ObjectKind::Counter, "counter"),
    );
    let (list_wait, list) = Listing::List.start(svc, None, 1);
    let (scan_wait, scan) = Listing::Scan.start(svc, None, 1);
    let saw_list = list_wait.recv_timeout(WAIT);
    let saw_scan = scan_wait.recv_timeout(WAIT);
    let unlocked = svc.catalog.try_write().is_ok();
    let writer = unrelated_create(svc);
    let wrote = finishes_within(&writer, Duration::from_millis(150));
    let waited = !list.is_finished() && !scan.is_finished();
    let published = publishing.finish();
    let (list, scan, writer) = (
        list.join().unwrap(),
        scan.join().unwrap(),
        writer.join().unwrap(),
    );
    assert!(
        waited && wrote && unlocked,
        "waited={waited}, writer={wrote}, unlocked={unlocked}, list={list:?}, scan={scan:?}"
    );
    let id = published.unwrap().object_id;
    assert_eq!((saw_list.unwrap(), saw_scan.unwrap()), (id, id));
    writer.unwrap();
    assert_eq!(list.unwrap().names, ["counter"]);
    let page = scan.unwrap();
    assert_eq!(page.names, ["counter"]);
    assert!(page.done);
    assert_eq!(page.cursor, "counter");
    assert_eq!(
        client.open_object(NS, "counter", None).unwrap().object_id,
        id
    );
    assert_eq!(svc.log().last_index(), before + 2);
}

#[test]
fn list_and_scan_wait_for_committed_creation_outside_the_catalog() {
    let (_nodes, _leader, svc) = publisher_cluster();
    let (server, mut c) = serve_without_reaper(svc);
    read_during_commit(server.service(), &mut c);
}

#[test]
fn local_open_list_and_scan_wait_for_group_commit_publication() {
    let dir = super::super::tests::fresh_dir("publication-reads");
    let (log, mut svc) = group_commit_service(dir.path());
    svc.cfg.time_durable_writes = true;
    let (server, mut c) = serve_without_reaper(svc);
    let svc = server.service();
    let publishing = publisher(
        svc,
        &AFTER_CREATE_COMMIT,
        named(ObjectKind::Counter, "local"),
    );
    let waits = svc.durable_timing().gate_waits;
    let reader = svc.clone();
    let (seen, waits_on) = mpsc::channel();
    let opening = thread::spawn(move || {
        READ_WAIT.set(Some(seen));
        open(&reader, "local", None)
    });
    let waiting = waits_on.recv_timeout(Duration::from_millis(250)).is_ok()
        && !opening.is_finished()
        && svc.durable_timing().gate_waits == waits;
    let published = publishing.finish();
    let opened = opening.join().unwrap();
    assert!(waiting, "open={opened:?}");
    let id = opened.unwrap();
    assert_eq!(id, published.unwrap().object_id);
    // Keep the next listing confined to its own named counter.
    assert!(c.delete_object(id).unwrap());
    read_during_commit(svc, &mut c);
    assert_eq!(log.last_index(), 4);
}

#[test]
fn both_listings_omit_a_publisher_before_it_takes_its_gate() {
    let (_nodes, leader, svc) = publisher_cluster();
    let (server, _) = serve_without_reaper(svc);
    let svc = server.service();
    let p = publisher(
        svc,
        &AFTER_CATALOG_INSERT,
        named(ObjectKind::Counter, "counter"),
    );
    let start = Instant::now();
    let empty = Listing::Scan.read(svc, None, 1);
    let visible = svc.create_or_open_internal(named(ObjectKind::Counter, "a"));
    let list = Listing::List.read(svc, None, 1);
    let scan = Listing::Scan.read(svc, None, 1);
    let elapsed = start.elapsed();
    let tail = leader.last_index();
    let published = p.finish().unwrap();
    assert!(elapsed < svc.log().proposal_timeout(), "{elapsed:?}");
    assert_eq!(
        empty.unwrap(),
        Page {
            names: vec![],
            cursor: String::new(),
            done: true
        }
    );
    assert_eq!(visible.unwrap().object_id, 2);
    assert_eq!(list.unwrap().names, ["a"]);
    assert_eq!(
        scan.unwrap(),
        Page {
            names: vec!["a".into()],
            cursor: "a".into(),
            done: true
        }
    );
    assert_eq!((tail, published.object_id, leader.last_index()), (2, 1, 3));
}

fn deadline_for_two_publishers(listing: Listing) {
    let (nodes, i) = three_voters();
    let budget = Duration::from_millis(160);
    let svc = DataService::with_raft_log(
        DataServiceConfig::default(),
        Arc::new(RaftDataLog::from_node(nodes[i].clone()).with_proposal_timeout(budget)),
        Arc::new(MemoryStore::new()),
        Arc::new(crate::ManualClock::new(1000)),
    )
    .unwrap();
    let (server, _) = serve_without_reaper(svc);
    let svc = server.service();
    let a = publisher(svc, &AFTER_CREATE_COMMIT, named(ObjectKind::Counter, "a"));
    let b = publisher(svc, &AFTER_CREATE_COMMIT, named(ObjectKind::Counter, "b"));
    let (seen, read) = listing.start(svc, None, 10);
    let first = seen.recv_timeout(WAIT);
    let start = Instant::now();
    let writer = unrelated_create(svc);
    let wrote = finishes_within(&writer, budget / 3);
    thread::sleep((budget * 2 / 3).saturating_sub(start.elapsed()));
    // ListObjects walks a hash map. Release the publisher the request actually met first.
    let (first_p, last_p) = if first == Ok(2) { (b, a) } else { (a, b) };
    let first_p = first_p.finish();
    let bound = budget + budget / 3;
    let timed_out = finishes_within(&read, bound.saturating_sub(start.elapsed()));
    let elapsed = start.elapsed();
    let last_p = last_p.finish();
    let reply = read.join().unwrap();
    writer.join().unwrap().unwrap();
    assert!(
        matches!(first, Ok(1 | 2)) && wrote && timed_out && elapsed >= budget * 4 / 5,
        "first={first:?}, writer={wrote}, elapsed={elapsed:?}, timed_out={timed_out}, reply={reply:?}"
    );
    assert!(
        matches!(reply, Err(DataError::Timeout(ref msg)) if msg == "an object's creation is still being logged"),
        "{reply:?}"
    );
    assert!(first_p.unwrap().created && last_p.unwrap().created);
    assert_eq!(nodes[i].last_index(), 4);
}

#[test]
fn list_uses_one_timeout_for_two_publishers() {
    deadline_for_two_publishers(Listing::List);
}

#[test]
fn scan_uses_one_timeout_for_two_publishers() {
    deadline_for_two_publishers(Listing::Scan);
}

fn one_reread(listing: Listing) {
    let (_nodes, leader, svc) = publisher_cluster();
    let (server, mut c) = serve_without_reaper(svc);
    let svc = server.service();
    for (kind, name) in [
        (ObjectKind::Counter, "a"),
        (ObjectKind::Counter, "c"),
        (ObjectKind::Dict, "d"),
        (ObjectKind::Counter, "e"),
        (ObjectKind::Counter, "f"),
    ] {
        c.create_or_open(&named(kind, name)).unwrap();
    }
    let free = publisher(svc, &AFTER_CATALOG_INSERT, named(ObjectKind::Counter, "bb"));
    let first = publisher(svc, &AFTER_CREATE_COMMIT, named(ObjectKind::Counter, "b"));
    let start = Instant::now();
    let (seen, read) = listing.start(svc, Some("a"), 2);
    let waiting = seen.recv_timeout(WAIT);
    let unlocked = svc.catalog.try_write().is_ok();
    // This name exists only on the second walk. Its gate remains held past the reply.
    let late = publisher(svc, &AFTER_CREATE_COMMIT, named(ObjectKind::Counter, "bc"));
    let first = first.finish();
    let prompt = finishes_within(
        &read,
        (svc.log().proposal_timeout() / 2).saturating_sub(start.elapsed()),
    );
    let late_result = late.finish();
    let page = read.join().unwrap();
    let free_result = free.finish();
    let p = first.unwrap();
    assert!(
        waiting == Ok(p.object_id) && unlocked && prompt,
        "first={waiting:?}, unlocked={unlocked}, prompt={prompt} after {:?}, page={page:?}",
        start.elapsed()
    );
    assert!(late_result.unwrap().created && free_result.unwrap().created);
    let page = page.unwrap();
    match listing {
        Listing::List => {
            let mut names = page.names;
            names.sort();
            assert_eq!(names, ["a", "b", "c", "e", "f"]);
        }
        Listing::Scan => {
            assert_eq!(page.names, ["b", "c"]);
            assert_eq!(page.cursor, "c");
            assert!(!page.done);
            let last = listing.read(svc, Some(&page.cursor), 2).unwrap();
            assert_eq!(last.names, ["e", "f"]);
            assert!(last.done);
            assert_eq!(last.cursor, "f");
        }
    }
    assert_eq!(leader.last_index(), 9);
}

#[test]
fn list_reads_again_once_and_omits_the_still_pending_names() {
    one_reread(Listing::List);
}

#[test]
fn scan_restarts_its_filtered_page_once_from_the_callers_cursor() {
    one_reread(Listing::Scan);
}

#[test]
fn a_regional_sync_refuses_the_replacement_entry_after_recovery() {
    let (_nodes, leader, svc) = publisher_cluster();
    let (server, mut c) = serve_without_reaper(svc);
    let svc = server.service();
    for kind in [ObjectKind::Counter, ObjectKind::Dict] {
        let name = if kind == ObjectKind::Counter {
            "counter"
        } else {
            "dict"
        };
        let id = c.create_or_open(&named(kind, name)).unwrap().object_id;
        let before = leader.last_index();
        let writer = svc.clone();
        let held = Paused::at(&AFTER_SYNC_OPEN, move || sync(&writer, kind, name, 7));
        let recovery = svc.recover_leadership();
        let reply = held.finish();
        assert_eq!(recovery.unwrap(), before);
        assert!(
            matches!(&reply, Err(DataError::NotLeader { msg, .. }) if msg == "the object was replaced while it was opened"),
            "{reply:?}"
        );
        assert_eq!(leader.last_index(), before);
        assert_eq!(c.open_object(NS, name, None).unwrap().object_id, id);
    }
}

fn local_delete_during_sync(kind: ObjectKind) {
    let (server, mut client) = serve_without_reaper(DataService::in_memory());
    let svc = server.service();
    let id = client
        .create_or_open(&named(kind, "gone"))
        .unwrap()
        .object_id;
    let writer = svc.clone();
    let held = Paused::at(&AFTER_SYNC_OPEN, move || sync(&writer, kind, "gone", 7));
    let before = svc.log().last_index();
    let deleted = client.delete_object(id);
    let at_delete = svc.log().last_index();
    let reply = held.finish();
    let tail = svc.log().last_index();
    let reopened = client.open_object(NS, "gone", None);
    eprintln!(
        "local delete {kind:?}, sync {reply:?}, {before}->{at_delete}->{tail}, open {reopened:?}"
    );
    assert!(deleted.unwrap());
    assert_eq!((at_delete, tail), (before + 1, before + 1));
    assert!(matches!(reopened, Err(DataError::NotFound(_))));
    assert!(matches!(reply, Err(DataError::NotFound(_))), "{reply:?}");
}

#[test]
fn counter_sync_after_local_delete_misses() {
    local_delete_during_sync(ObjectKind::Counter);
}

#[test]
fn dict_sync_after_local_delete_misses() {
    local_delete_during_sync(ObjectKind::Dict);
}

fn sync_during_replay(replicated: bool, cut: Cut) -> (Result<i64, DataError>, Vec<u8>) {
    let voters = replicated.then(three_voters);
    let log: Arc<dyn DataLog> = match &voters {
        Some((nodes, i)) => Arc::new(RaftDataLog::new(nodes[*i].clone())),
        None => Arc::new(LocalWalDataLog::in_memory()),
    };
    let serve = || {
        serve_without_reaper(
            DataService::open(
                DataServiceConfig::default(),
                log.clone(),
                Arc::new(MemoryStore::new()),
                Arc::new(crate::ManualClock::new(1000)),
            )
            .unwrap(),
        )
    };
    let (server, mut c) = serve();
    let svc = server.service();
    let id = c
        .create_or_open(&named(ObjectKind::Counter, "gone"))
        .unwrap()
        .object_id;
    let (_other, mut deleter) = serve();
    let writer = svc.clone();
    let held = Paused::at(cut, move || sync(&writer, ObjectKind::Counter, "gone", 7));
    let before = log.last_index();
    let deleted = deleter.delete_object(id);
    let recovery = svc.recover_leadership();
    let at_delete = log.last_index();
    let reply = held.finish();
    let tail = log.last_index();
    let reopened = c.open_object(NS, "gone", None);
    let suffix: Vec<_> = log
        .replay_from(at_delete + 1)
        .unwrap()
        .into_iter()
        .map(|r| r.payload[0])
        .collect();
    eprintln!(
        "replay replicated={replicated}, sync {reply:?}, {before}->{at_delete}->{tail}, suffix {suffix:?}, open {reopened:?}"
    );
    assert!(deleted.unwrap());
    assert_eq!(recovery.unwrap(), at_delete);
    assert_eq!(at_delete, before + 1);
    assert!(matches!(reopened, Err(DataError::NotFound(_))));
    (reply, suffix)
}

fn replay_removes_opened_object(replicated: bool) {
    let (reply, suffix) = sync_during_replay(replicated, &AFTER_SYNC_OPEN);
    assert!(
        matches!(reply, Err(DataError::NotFound(_))) && suffix.is_empty(),
        "{reply:?}, {suffix:?}"
    );
}

#[test]
fn local_sync_after_replayed_delete_misses() {
    replay_removes_opened_object(false);
}

#[test]
fn replicated_sync_after_replayed_delete_misses() {
    replay_removes_opened_object(true);
}

const READ_BUDGET: Duration = Duration::from_millis(500);

fn listing_after_read_index(listing: Listing, release_early: bool) {
    let (_nodes, leader, svc) = publisher_cluster();
    let (server, _) = serve_without_reaper(svc);
    let svc = server.service();
    let publisher = publisher(
        svc,
        &AFTER_CREATE_COMMIT,
        named(ObjectKind::Counter, "pending"),
    );
    let reader = svc.clone();
    let (seen, waits_on) = mpsc::channel();
    let held = Paused::at(&crate::raft_log::AT_READ_INDEX, move || {
        READ_WAIT.set(Some(seen));
        let start = Instant::now();
        let reply = listing.read(&reader, None, 10);
        (reply, start.elapsed())
    });
    thread::sleep(READ_BUDGET * 3 / 4);
    let _ = held.release.send(());
    let (published, (reply, elapsed), prompt) = if release_early {
        let _ = waits_on.recv_timeout(READ_BUDGET / 10);
        (publisher.finish(), held.finish(), true)
    } else {
        let prompt = finishes_within(held.task.as_ref().unwrap(), READ_BUDGET * 5 / 4);
        // Even a reader with an unbounded wait can now finish.
        let published = publisher.finish();
        (published, held.finish(), prompt)
    };
    eprintln!("budget {listing:?} early={release_early}, elapsed={elapsed:?}, reply={reply:?}");
    assert!(published.unwrap().created);
    assert_eq!(leader.last_index(), 2);
    assert!(
        prompt && elapsed <= READ_BUDGET * 5 / 4,
        "{elapsed:?} {reply:?}"
    );
    if release_early {
        assert_eq!(reply.unwrap().names, ["pending"]);
    } else {
        assert!(elapsed >= READ_BUDGET);
        assert!(
            matches!(reply, Err(DataError::Timeout(ref msg)) if msg == "an object's creation is still being logged"),
            "{reply:?}"
        );
    }
}

#[test]
fn list_charges_read_index_to_the_publication_deadline() {
    listing_after_read_index(Listing::List, false);
}

#[test]
fn scan_charges_read_index_to_the_publication_deadline() {
    listing_after_read_index(Listing::Scan, false);
}

#[test]
fn list_includes_a_name_published_inside_the_read_index_budget() {
    listing_after_read_index(Listing::List, true);
}

#[test]
fn scan_includes_a_name_published_inside_the_read_index_budget() {
    listing_after_read_index(Listing::Scan, true);
}

fn bounded_open(granted: bool, release_early: bool) {
    let (nodes, leader, svc) = publisher_cluster();
    let (server, _) = serve_without_reaper(svc);
    let svc = server.service();
    let (_follower, mut observer) =
        follower(nodes.iter().find(|n| !Arc::ptr_eq(n, &leader)).unwrap());
    let publisher = publisher(
        svc,
        &AFTER_CREATE_COMMIT,
        named(ObjectKind::Counter, "pending"),
    );
    assert!(wait_for(|| nodes.iter().all(|n| n.applied_index() == 2)));
    let id = observer
        .open_object_with_flags(NS, "pending", None, FLAG_STALE_OK)
        .unwrap()
        .object_id;
    let reader = svc.clone();
    let (seen, waits_on) = mpsc::channel();
    let task = thread::spawn(move || {
        READ_WAIT.set(Some(seen));
        let start = Instant::now();
        let reply = open(&reader, "pending", granted.then(|| grant_for(id)));
        (reply, start.elapsed())
    });
    let prompt = if release_early {
        let _ = waits_on.recv_timeout(READ_BUDGET / 4);
        true
    } else {
        finishes_within(&task, READ_BUDGET * 5 / 4)
    };
    let before = leader.last_index();
    let published = publisher.finish();
    let (reply, elapsed) = task.join().unwrap();
    eprintln!(
        "bounded open grant={granted} early={release_early}, elapsed={elapsed:?}, reply={reply:?}, tail={before}->{}",
        leader.last_index()
    );
    assert_eq!(published.unwrap().object_id, id);
    assert_eq!((before, leader.last_index()), (2, 2));
    assert!(
        prompt && elapsed < READ_BUDGET * 5 / 4,
        "{reply:?} after {elapsed:?}"
    );
    if release_early {
        assert_eq!(reply.unwrap(), id);
    } else {
        assert!(elapsed >= READ_BUDGET);
        assert!(
            matches!(reply, Err(DataError::Timeout(ref msg)) if msg == "an object's creation is still being logged"),
            "{reply:?}"
        );
    }
}

#[test]
fn plain_open_times_out_at_publication_deadline() {
    bounded_open(false, false);
}
#[test]
fn granted_open_times_out_at_publication_deadline() {
    bounded_open(true, false);
}
#[test]
fn plain_open_finishes_inside_publication_deadline() {
    bounded_open(false, true);
}
#[test]
fn granted_open_finishes_inside_publication_deadline() {
    bounded_open(true, true);
}

#[test]
fn open_does_not_wait_for_a_publisher_that_takes_the_gate_after_it_looked() {
    let (_nodes, leader, svc) = publisher_cluster();
    let (server, _) = serve_without_reaper(svc);
    let svc = server.service();
    let writer = svc.clone();
    let (reached, committed) = mpsc::channel();
    let (release, held) = mpsc::channel::<()>();
    let publishing = Paused::at(&AFTER_CATALOG_INSERT, move || {
        AFTER_CREATE_COMMIT.set(Some(Box::new(move || {
            let _ = reached.send(());
            let _ = held.recv_timeout(WAIT);
        })));
        writer.create_or_open_internal(named(ObjectKind::Counter, "pending"))
    });
    let reader = svc.clone();
    let opening = Paused::at(&AFTER_OPEN_SETTLED, move || open(&reader, "pending", None));
    let _ = publishing.release.send(());
    let commit = committed.recv_timeout(WAIT);
    let _ = opening.release.send(());
    let prompt = finishes_within(opening.task.as_ref().unwrap(), READ_BUDGET / 2);
    let _ = release.send(());
    let published = publishing.finish();
    let reply = opening.finish();
    assert!(commit.is_ok(), "the publisher did not commit its CREATE");
    assert!(prompt, "the open waited at the gate: {reply:?}");
    assert!(matches!(reply, Err(DataError::NotFound(_))), "{reply:?}");
    assert_eq!(published.unwrap().object_id, 1);
    assert_eq!(leader.last_index(), 2);
    assert_eq!(open(svc, "pending", None).unwrap(), 1);
}

/// The read starts waiting on a committed, unmarked creation; the entry is then marked while
/// its gate stays held, as by a later writer of the object.
fn read_past_a_later_gate_holder<T: Send + 'static>(
    read: impl FnOnce(&DataService) -> Result<T, DataError> + Send + 'static,
) -> T {
    let (_nodes, _leader, svc) = publisher_cluster();
    let (server, _) = serve_without_reaper(svc);
    let svc = server.service();
    let writer = svc.clone();
    let (reached, marked) = mpsc::channel();
    let (release, held) = mpsc::channel::<()>();
    let publishing = Paused::at(&AFTER_CREATE_COMMIT, move || {
        AFTER_CREATE_MARKED.set(Some(Box::new(move || {
            let _ = reached.send(());
            let _ = held.recv_timeout(WAIT);
        })));
        writer.create_or_open_internal(named(ObjectKind::Counter, "published"))
    });
    let reader = svc.clone();
    let (seen, waits_on) = mpsc::channel();
    let task = thread::spawn(move || {
        READ_WAIT.set(Some(seen));
        read(&reader)
    });
    let waited = waits_on.recv_timeout(WAIT);
    let _ = publishing.release.send(());
    let marked = marked.recv_timeout(WAIT);
    let prompt = finishes_within(&task, READ_BUDGET / 2);
    let _ = release.send(());
    let published = publishing.finish();
    let reply = task.join().unwrap();
    assert!(waited.is_ok(), "the read did not wait for the publisher");
    assert!(marked.is_ok(), "the publisher did not mark its entry");
    assert!(prompt, "the read waited at the gate of a published object");
    published.unwrap();
    reply.unwrap()
}

#[test]
fn open_answers_a_published_object_whose_gate_a_writer_holds() {
    assert_eq!(
        read_past_a_later_gate_holder(|svc| open(svc, "published", None)),
        1
    );
}

#[test]
fn list_answers_a_published_object_whose_gate_a_writer_holds() {
    let page = read_past_a_later_gate_holder(|svc| Listing::List.read(svc, None, 10));
    assert_eq!(page.names, ["published"]);
}

#[test]
fn scan_answers_a_published_object_whose_gate_a_writer_holds() {
    let page = read_past_a_later_gate_holder(|svc| Listing::Scan.read(svc, None, 10));
    assert_eq!(page.names, ["published"]);
}

/// The read reaches its deadline behind a committed, unmarked creation; the publisher marks
/// the entry and returns before the read looks at it again.
fn read_published_at_the_deadline<T: Send + 'static>(
    read: impl FnOnce(&DataService) -> Result<T, DataError> + Send + 'static,
) -> T {
    let (_nodes, _leader, svc) = publisher_cluster();
    let (server, _) = serve_without_reaper(svc);
    let svc = server.service();
    let publishing = publisher(
        svc,
        &AFTER_CREATE_COMMIT,
        named(ObjectKind::Counter, "published"),
    );
    let reader = svc.clone();
    let reading = Paused::at(&AT_READ_DEADLINE, move || read(&reader));
    publishing.finish().unwrap();
    reading.finish().unwrap()
}

#[test]
fn open_answers_an_object_published_as_its_deadline_passed() {
    assert_eq!(
        read_published_at_the_deadline(|svc| open(svc, "published", None)),
        1
    );
}

#[test]
fn list_answers_an_object_published_as_its_deadline_passed() {
    let page = read_published_at_the_deadline(|svc| Listing::List.read(svc, None, 10));
    assert_eq!(page.names, ["published"]);
}

#[test]
fn scan_answers_an_object_published_as_its_deadline_passed() {
    let page = read_published_at_the_deadline(|svc| Listing::Scan.read(svc, None, 10));
    assert_eq!(page.names, ["published"]);
}

#[test]
fn granted_create_or_open_counts_its_wait_from_dispatch() {
    let (nodes, leader, svc) = publisher_cluster();
    let (server, _) = serve_without_reaper(svc);
    let svc = server.service();
    let (_follower, mut observer) =
        follower(nodes.iter().find(|n| !Arc::ptr_eq(n, &leader)).unwrap());
    let publishing = publisher(
        svc,
        &AFTER_CREATE_COMMIT,
        named(ObjectKind::Counter, "next"),
    );
    assert!(wait_for(|| nodes.iter().all(|n| n.applied_index() == 2)));
    let id = observer
        .open_object_with_flags(NS, "next", None, FLAG_STALE_OK)
        .unwrap()
        .object_id;
    // The request spends three quarters of its budget before it can look the name up.
    let catalog = svc.catalog.write().unwrap();
    let reader = svc.clone();
    let (dispatching, dispatched) = mpsc::channel();
    let task = thread::spawn(move || {
        let mut req = BinWriter::new();
        named(ObjectKind::Counter, "next").encode(&mut req);
        let start = Instant::now();
        let _ = dispatching.send(());
        let reply = reader
            .dispatch_frame_for_caller(
                0,
                Caller::Job(&grant_for(id)),
                Opcode::CreateOrOpenObject,
                0,
                1,
                req.into_vec(),
                &mut BinWriter::new(),
            )
            .0;
        (reply, start.elapsed())
    });
    let dispatched = dispatched.recv_timeout(WAIT);
    thread::sleep(READ_BUDGET * 3 / 4);
    drop(catalog);
    let prompt = finishes_within(&task, READ_BUDGET);
    let published = publishing.finish();
    let (reply, elapsed) = task.join().unwrap();
    assert!(dispatched.is_ok(), "the request was not dispatched");
    assert_eq!(published.unwrap().object_id, id);
    assert!(
        prompt && elapsed >= READ_BUDGET && elapsed < READ_BUDGET * 5 / 4,
        "{elapsed:?} {reply:?}"
    );
    assert!(
        matches!(reply, Err(DataError::Timeout(ref msg)) if msg == "an object's creation is still being logged"),
        "{reply:?}"
    );
}

#[test]
fn granted_create_or_open_gets_a_fresh_publication_budget() {
    let (nodes, leader, svc) = publisher_cluster();
    let (server, _) = serve_without_reaper(svc);
    let svc = server.service();
    let (_follower, mut observer) =
        follower(nodes.iter().find(|n| !Arc::ptr_eq(n, &leader)).unwrap());
    let publishing = publisher(
        svc,
        &AFTER_CREATE_COMMIT,
        named(ObjectKind::Counter, "next"),
    );
    assert!(wait_for(|| nodes.iter().all(|n| n.applied_index() == 2)));
    let id = observer
        .open_object_with_flags(NS, "next", None, FLAG_STALE_OK)
        .unwrap()
        .object_id;
    let reader = svc.clone();
    let task = thread::spawn(move || {
        let previous = open(&reader, "absent", None);
        thread::sleep(READ_BUDGET);
        let mut req = BinWriter::new();
        named(ObjectKind::Counter, "next").encode(&mut req);
        let start = Instant::now();
        let reply = reader
            .dispatch_frame_for_caller(
                0,
                Caller::Job(&grant_for(id)),
                Opcode::CreateOrOpenObject,
                0,
                1,
                req.into_vec(),
                &mut BinWriter::new(),
            )
            .0;
        (previous, reply, start.elapsed())
    });
    let prompt = finishes_within(&task, READ_BUDGET * 5 / 2);
    let published = publishing.finish();
    let (previous, reply, elapsed) = task.join().unwrap();
    assert!(matches!(previous, Err(DataError::NotFound(_))));
    assert_eq!(published.unwrap().object_id, id);
    assert_eq!(leader.last_index(), 2);
    assert!(
        prompt && elapsed >= READ_BUDGET && elapsed < READ_BUDGET * 5 / 4,
        "{elapsed:?} {reply:?}"
    );
    assert!(
        matches!(reply, Err(DataError::Timeout(ref msg)) if msg == "an object's creation is still being logged"),
        "{reply:?}"
    );
}

#[derive(Default, Debug)]
struct ReadStats {
    reads: usize,
    waited: usize,
    longest: Duration,
    timeouts: usize,
    not_leader: usize,
    not_found: usize,
    missing: usize,
}

impl ReadStats {
    fn observe<T>(&mut self, reply: &Result<T, DataError>) {
        self.reads += 1;
        let wait = WAIT_TIME.take();
        self.waited += usize::from(!wait.is_zero());
        self.longest = self.longest.max(wait);
        self.timeouts += usize::from(matches!(reply, Err(DataError::Timeout(_))));
        self.not_leader += usize::from(matches!(reply, Err(DataError::NotLeader { .. })));
        self.not_found += usize::from(matches!(reply, Err(DataError::NotFound(_))));
    }
}

const PER_WRITER: usize = 500;
type Published = [Mutex<Vec<bool>>; 4];

fn load_name(writer: usize, sequence: usize) -> String {
    format!("{writer}-{sequence:03}")
}

fn read_during_load(
    svc: &DataService,
    listing: Option<Listing>,
    progress: &Published,
    deadline: Instant,
) -> ReadStats {
    let mut stats = ReadStats::default();
    loop {
        let completed = progress.each_ref().map(|p| p.lock().unwrap().clone());
        if let Some(listing) = listing {
            let mut names = HashSet::new();
            let mut cursor = None;
            loop {
                let reply = listing.read(svc, cursor.as_deref(), 200);
                stats.observe(&reply);
                let Ok(page) = reply else { break };
                names.extend(page.names);
                if page.done
                    || Instant::now() >= deadline
                    || cursor.as_ref().is_some_and(|prev| prev >= &page.cursor)
                {
                    break;
                }
                cursor = Some(page.cursor);
            }
            for (w, published) in completed.iter().enumerate() {
                stats.missing += published
                    .iter()
                    .enumerate()
                    .filter(|&(i, &ok)| ok && !names.contains(&load_name(w, i)))
                    .count();
            }
        } else {
            // Alternate the last acknowledged name with one the writer may be publishing.
            let w = (stats.reads / 2) % 4;
            let saved = &completed[w];
            let next = saved.len().min(PER_WRITER - 1);
            let index = if stats.reads.is_multiple_of(2) {
                saved.iter().rposition(|ok| *ok).unwrap_or(next)
            } else {
                next
            };
            let reply = open(svc, &load_name(w, index), None);
            stats.observe(&reply);
            stats.missing += usize::from(saved.get(index) == Some(&true) && reply.is_err());
        }
        if completed.iter().all(|p| p.len() == PER_WRITER) || Instant::now() >= deadline {
            return stats;
        }
    }
}

fn ordinary_publication(service: DataService) {
    let (server, _) = serve_without_reaper(service);
    let svc = server.service();
    let progress = &Published::default();
    let start = &std::sync::Barrier::new(7);
    let began = Instant::now();
    let deadline = began + Duration::from_secs(40);
    thread::scope(|scope| {
        let writers: Vec<_> = progress
            .iter()
            .enumerate()
            .map(|(w, saved)| {
                scope.spawn(move || {
                    start.wait();
                    let mut errors = Vec::new();
                    for n in 0..PER_WRITER {
                        let mut body = BinWriter::new();
                        named(ObjectKind::Counter, &load_name(w, n)).encode(&mut body);
                        let reply = svc
                            .dispatch_frame(
                                Opcode::CreateOrOpenObject,
                                0,
                                1,
                                body.into_vec(),
                                &mut BinWriter::new(),
                            )
                            .0;
                        saved.lock().unwrap().push(reply.is_ok());
                        if let Err(e) = reply {
                            errors.push(e);
                        }
                    }
                    errors
                })
            })
            .collect();
        let readers: Vec<_> = [None, Some(Listing::List), Some(Listing::Scan)]
            .into_iter()
            .map(|op| {
                scope.spawn(move || {
                    start.wait();
                    read_during_load(svc, op, progress, deadline)
                })
            })
            .collect();
        let errors: Vec<_> = writers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect();
        let stats: Vec<_> = readers.into_iter().map(|r| r.join().unwrap()).collect();
        eprintln!(
            "ordinary replicated={}, elapsed={:?}, write errors={errors:?}, open/list/scan={stats:?}",
            svc.log().is_replicated(),
            began.elapsed()
        );
        assert!(errors.is_empty(), "{errors:?}");
        for r in stats {
            assert_eq!((r.timeouts, r.missing), (0, 0));
        }
    });
}

#[test]
fn ordinary_publication_on_three_voters() {
    let (_nodes, _leader, svc) = publisher_cluster();
    ordinary_publication(svc);
}

#[test]
fn ordinary_publication_on_group_commit_wal() {
    let dir = super::super::tests::fresh_dir("ordinary-publication");
    let (_log, svc) = group_commit_service(dir.path());
    ordinary_publication(svc);
}

fn counter_add(svc: &DataService, oid: u64, delta: i64) -> Result<i64, DataError> {
    let mut body = BinWriter::with_capacity(16);
    body.write_u64(oid);
    body.write_i64(delta);
    let mut out = BinWriter::new();
    svc.dispatch_frame(
        Opcode::CounterAdd,
        crate::FLAG_DURABLE,
        1,
        body.into_vec(),
        &mut out,
    )
    .0?;
    BinReader::new(out.as_slice()).read_i64()
}

#[test]
fn replay_delete_retires_a_held_entry() {
    // Issue #2570: pause CounterAdd at AFTER_ADD_LOOKUP (which goes directly into durable_gate
    // without re-looking up the catalog) across a WAL_CMD_DELETE_OBJECT applied by replay in the
    // same term, covering both (a) a DELETE logged directly on the Raft log (retired == None
    // before replay) and (b) a timed-out local DeleteObject that commits and is later replayed
    // (retired == DeleteUnconfirmed before replay).
    let (nodes, i) = three_voters();
    let leader = &nodes[i];
    let log = Arc::new(
        RaftDataLog::new(leader.clone()).with_proposal_timeout(Duration::from_millis(250)),
    );
    let svc = DataService::with_raft_log(
        DataServiceConfig::default(),
        log,
        Arc::new(MemoryStore::new()),
        Arc::new(crate::ManualClock::new(1000)),
    )
    .unwrap();
    let (server, mut c) = serve_without_reaper(svc);
    let svc = server.service();

    // Case (a): DELETE applied solely by replay (no local DeleteObject handler ran on `svc`).
    let oid_a = c
        .create_or_open(&named(ObjectKind::Counter, "c-direct-replay"))
        .unwrap()
        .object_id;
    let term = leader.leader_term();
    let writer_a = svc.clone();
    let adding_a = Paused::at(&AFTER_ADD_LOOKUP, move || counter_add(&writer_a, oid_a, 7));

    let mut del_wal = BinWriter::with_capacity(16);
    del_wal.write_u8(WAL_CMD_DELETE_OBJECT);
    del_wal.write_u64(oid_a);
    let delete_idx_a = leader.propose(del_wal.into_vec()).unwrap().index;
    assert!(wait_for(|| {
        nodes.iter().all(|n| n.applied_index() >= delete_idx_a)
    }));
    assert_eq!(leader.leader_term(), term);

    svc.recover_leadership().unwrap();

    let add_err_a = adding_a.finish().unwrap_err();
    assert!(
        matches!(add_err_a, DataError::NotFound(_)),
        "held writer after direct replay DELETE must get NotFound, got {add_err_a:?}"
    );
    assert_eq!(
        leader.last_index(),
        delete_idx_a,
        "no write may be appended behind the replayed DELETE"
    );
    assert!(matches!(
        c.open_object(NS, "c-direct-replay", Some(ObjectKind::Counter)),
        Err(DataError::NotFound(_))
    ));

    // Case (b): single proposer, timed-out DeleteObject commits after partition heals, then
    // replay applies WAL_CMD_DELETE_OBJECT in the same term.
    let oid_b = c
        .create_or_open(&named(ObjectKind::Counter, "c-timeout-replay"))
        .unwrap()
        .object_id;
    let create_idx_b = leader.last_index();
    let writer_b = svc.clone();
    let adding_b = Paused::at(&AFTER_ADD_LOOKUP, move || counter_add(&writer_b, oid_b, 7));

    partition_followers(&nodes, leader, true);
    let del_err = c.delete_object(oid_b).unwrap_err();
    assert!(
        matches!(del_err, DataError::Timeout(_)),
        "expected Timeout on partitioned delete, got {del_err:?}"
    );
    partition_followers(&nodes, leader, false);

    let delete_idx_b = create_idx_b + 1;
    assert!(wait_for(|| {
        nodes.iter().all(|n| n.applied_index() >= delete_idx_b)
    }));
    assert_eq!(leader.leader_term(), term);

    svc.recover_leadership().unwrap();

    let add_err_b = adding_b.finish().unwrap_err();
    assert!(
        matches!(add_err_b, DataError::NotFound(_)),
        "held writer after timed-out + replayed DELETE must get NotFound, got {add_err_b:?}"
    );
    assert_eq!(
        leader.last_index(),
        delete_idx_b,
        "no write may be appended behind the timed-out + replayed DELETE"
    );
    assert!(matches!(
        c.open_object(NS, "c-timeout-replay", Some(ObjectKind::Counter)),
        Err(DataError::NotFound(_))
    ));
}

#[test]
fn timed_out_delete_blocks_a_held_writer_and_allows_delete_retry() {
    // Issue #2570: even before any replay/resync runs, a DELETE whose append timed out marks the
    // entry DeleteUnconfirmed so a held writer is refused Timeout (and appends nothing), while a
    // retried DeleteObject once quorum returns succeeds cleanly and unlinks the object.
    let (nodes, i) = three_voters();
    let leader = &nodes[i];
    let log = Arc::new(
        RaftDataLog::from_node(leader.clone()).with_proposal_timeout(Duration::from_millis(250)),
    );
    let svc = DataService::with_raft_log(
        DataServiceConfig::default(),
        log,
        Arc::new(MemoryStore::new()),
        Arc::new(crate::ManualClock::new(1000)),
    )
    .unwrap();
    let (server, mut c) = serve_without_reaper(svc);
    let svc = server.service();

    let oid = c
        .create_or_open(&named(ObjectKind::Counter, "c2"))
        .unwrap()
        .object_id;
    let create_idx = leader.last_index();

    let writer = svc.clone();
    let adding = Paused::at(&AFTER_ADD_LOOKUP, move || counter_add(&writer, oid, 7));

    partition_followers(&nodes, leader, true);
    let del_err = c.delete_object(oid).unwrap_err();
    assert!(
        matches!(del_err, DataError::Timeout(_)),
        "expected Timeout on partitioned delete, got {del_err:?}"
    );
    partition_followers(&nodes, leader, false);

    let delete_idx = create_idx + 1;
    assert!(wait_for(|| {
        nodes.iter().all(|n| n.applied_index() >= delete_idx)
    }));

    // Resume the held writer WITHOUT running recover_leadership().
    let add_err = adding.finish().unwrap_err();
    assert!(
        matches!(add_err, DataError::Timeout(_)),
        "held writer after timed-out DELETE must get Timeout, got {add_err:?}"
    );
    assert_eq!(
        leader.last_index(),
        delete_idx,
        "no write may be appended behind the timed-out DELETE"
    );

    // Retrying DeleteObject on the same leader succeeds and unlinks the object.
    c.delete_object(oid).unwrap();
    assert!(matches!(
        c.open_object(NS, "c2", Some(ObjectKind::Counter)),
        Err(DataError::NotFound(_))
    ));
}
