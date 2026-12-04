#![forbid(unsafe_code)]

//! Deterministic schedule tests for Part 2 of #2184, #2261 item 2, and #2195:
//! - Same-term heartbeat vs reaper session expiry (replicated + local).
//! - Session ID monotonicity across `recover_leadership` snapshot replacement.
//! - Delayed session close / unlink not removing a reused object ID.
//! - Racing ephemeral create vs grant raise / fenced-session supersession.
//! - Local-WAL burst writes (`CounterAdd`, `DictPut`, `DictDelete`, `RingAppend`, `QueuePut`)
//!   prepared against an unlogged fenced-session object revoked by a higher epoch.
//! - Replicated anonymous session-bound create + guessed-ID add + session close.

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BinWriter, Clock, CreateOrOpenReq, DataClient, DataError, DataLog, DataLogEntry, DataServer,
    DataServerHandle, DataService, DataServiceConfig, DurabilityMode, FLAG_DURABLE,
    FRAME_HEADER_LEN, FrameHeader, ListenEndpoint, LocalWalDataLog, ManualClock, ObjectKind,
    Opcode, RawFrameHeader, StatusCode,
};
use rvisor_infra_svid::{DataGrantIssuer, DataGrantKeyPair, DataGrantVerifier};
use rvisor_protocol::{Attempt, DataGrant, JobId, LeaderTerm, PlacementEpoch};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const WAL_CMD_CREATE_OBJECT: u8 = 1;
const WAL_CMD_DELETE_OBJECT: u8 = 2;
const WAL_CMD_SESSION_OPEN: u8 = 21;
const WAL_CMD_SESSION_HEARTBEAT: u8 = 22;
const WAL_CMD_SESSION_CLOSE: u8 = 23;
const WAL_CMD_SESSION_OPEN_FENCED: u8 = 24;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-data-slp2-{tag}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn connect_client(server: &DataServerHandle) -> DataClient {
    let c = DataClient::connect_str(&server.bound_addr().to_string()).unwrap();
    let timeout = Some(Duration::from_secs(8));
    c.set_timeouts(timeout, timeout).unwrap();
    c
}

fn join_bounded<T>(handle: thread::JoinHandle<T>) -> T {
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

/// Programmable replicated `DataLog` for deterministic schedule tests.
struct ReplicatedScheduleLog {
    term: AtomicU64,
    records: Mutex<Vec<DataLogEntry>>,
    snapshot: Mutex<Option<(u64, Vec<u8>)>>,
    pause_cmd: Mutex<Option<u8>>,
    pause_state: Mutex<(bool, bool)>,
    pause_cv: Condvar,
    timeout_after_append: AtomicBool,
    clock_ms: AtomicU64,
}

impl ReplicatedScheduleLog {
    fn new() -> Self {
        Self {
            term: AtomicU64::new(1),
            records: Mutex::new(Vec::new()),
            snapshot: Mutex::new(None),
            pause_cmd: Mutex::new(None),
            pause_state: Mutex::new((false, false)),
            pause_cv: Condvar::new(),
            timeout_after_append: AtomicBool::new(false),
            clock_ms: AtomicU64::new(1_000),
        }
    }

    fn arm_pause(&self, cmd: u8) {
        let mut st = self.pause_state.lock().unwrap();
        *st = (false, false);
        *self.pause_cmd.lock().unwrap() = Some(cmd);
    }

    fn wait_paused(&self) {
        let g = self.pause_state.lock().unwrap();
        let (g, _) = self
            .pause_cv
            .wait_timeout_while(g, Duration::from_secs(8), |st| !st.0)
            .unwrap();
        assert!(g.0, "timed out waiting for replicated WAL append pause");
    }

    fn release_pause(&self) {
        let mut st = self.pause_state.lock().unwrap();
        st.1 = true;
        self.pause_cv.notify_all();
    }

    fn maybe_pause(&self, payload: &[u8]) {
        let Some(&cmd) = payload.first() else {
            return;
        };
        let matched = {
            let mut armed = self.pause_cmd.lock().unwrap();
            if *armed == Some(cmd) {
                *armed = None;
                true
            } else {
                false
            }
        };
        if matched {
            let mut st = self.pause_state.lock().unwrap();
            st.0 = true;
            self.pause_cv.notify_all();
            let _ = self
                .pause_cv
                .wait_timeout_while(st, Duration::from_secs(8), |s| !s.1)
                .unwrap();
        }
    }

    fn set_snapshot(&self, idx: u64, bytes: Vec<u8>) {
        *self.snapshot.lock().unwrap() = Some((idx, bytes));
    }

    fn snapshot_records(&self) -> Vec<DataLogEntry> {
        self.records.lock().unwrap().clone()
    }

    fn push_raw(&self, payload: Vec<u8>) -> u64 {
        let mut recs = self.records.lock().unwrap();
        let idx = recs.len() as u64 + 1;
        recs.push(DataLogEntry {
            index: idx,
            term: self.leader_term(),
            payload,
        });
        idx
    }

    fn clock_now(&self) -> u64 {
        self.clock_ms.load(Ordering::Acquire)
    }
}

impl Clock for ReplicatedScheduleLog {
    fn now_ms(&self) -> u64 {
        self.clock_ms.load(Ordering::Acquire)
    }
}

impl DataLog for ReplicatedScheduleLog {
    fn is_replicated(&self) -> bool {
        true
    }

    fn is_leader(&self) -> bool {
        true
    }

    fn has_state_snapshot(&self) -> bool {
        self.snapshot.lock().unwrap().is_some()
    }

    fn linearize_barrier(&self) -> Result<u64, DataError> {
        Ok(self.last_index())
    }

    fn actor_read_index(&self) -> Result<u64, DataError> {
        self.linearize_barrier()
    }

    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        self.maybe_pause(payload);
        let idx = self.push_raw(payload.to_vec());
        if self.timeout_after_append.swap(false, Ordering::AcqRel) {
            return Err(DataError::Timeout("injected timeout after append".into()));
        }
        Ok(idx)
    }

    fn append_for_term(&self, payload: &[u8], term: LeaderTerm) -> Result<u64, DataError> {
        if term != self.leader_term() {
            return Err(DataError::NotLeader {
                leader_addr: String::new(),
                msg: "stale term".into(),
            });
        }
        self.append(payload)
    }

    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        payloads.iter().map(|p| self.append(p)).collect()
    }

    fn replay_from(&self, from_index: u64) -> Result<Vec<DataLogEntry>, DataError> {
        Ok(self
            .records
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.index >= from_index)
            .cloned()
            .collect())
    }

    fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, DataError> {
        Ok(self.snapshot.lock().unwrap().clone())
    }

    fn leader_term(&self) -> LeaderTerm {
        LeaderTerm(self.term.load(Ordering::Acquire))
    }

    fn advance_leader_term(&self, term: LeaderTerm) -> Result<LeaderTerm, DataError> {
        let cur = self.term.fetch_max(term.0, Ordering::AcqRel).max(term.0);
        Ok(LeaderTerm(cur))
    }

    fn last_index(&self) -> u64 {
        self.records.lock().unwrap().last().map_or(0, |e| e.index)
    }

    fn compact_up_to(&self, _up_to_index: u64) -> Result<(), DataError> {
        Ok(())
    }

    fn flush(&self) -> Result<(), DataError> {
        Ok(())
    }
}

fn start_replicated(log: Arc<ReplicatedScheduleLog>) -> (DataServerHandle, DataClient) {
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::clone(&log) as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::clone(&log) as Arc<dyn Clock>,
        )
        .unwrap(),
    );
    svc.start_serving().unwrap();
    let server = DataServer::bind(ListenEndpoint::parse("127.0.0.1:0").unwrap(), svc)
        .unwrap()
        .spawn();
    let client = connect_client(&server);
    (server, client)
}

fn replay_replicated_log(
    records: Vec<DataLogEntry>,
    clock_ms: u64,
) -> (DataServerHandle, DataClient) {
    let replay_log = Arc::new(ReplicatedScheduleLog::new());
    replay_log.clock_ms.store(clock_ms, Ordering::Release);
    *replay_log.records.lock().unwrap() = records;
    start_replicated(replay_log)
}

/// Local `DataLog` wrapper around `LocalWalDataLog` that can pause on a specific WAL command,
/// capture its payload, and optionally fail the paused append with `DataError::Io`.
struct PauseableLocalLog {
    inner: LocalWalDataLog,
    pause_cmd: Mutex<Option<u8>>,
    fail_on_resume: AtomicBool,
    captured_payload: Mutex<Option<Vec<u8>>>,
    state: Mutex<(bool, bool)>,
    cv: Condvar,
}

impl PauseableLocalLog {
    fn new(inner: LocalWalDataLog) -> Self {
        Self {
            inner,
            pause_cmd: Mutex::new(None),
            fail_on_resume: AtomicBool::new(false),
            captured_payload: Mutex::new(None),
            state: Mutex::new((false, false)),
            cv: Condvar::new(),
        }
    }

    fn arm(&self, cmd: u8, fail_on_resume: bool) {
        let mut st = self.state.lock().unwrap();
        *st = (false, false);
        *self.captured_payload.lock().unwrap() = None;
        self.fail_on_resume.store(fail_on_resume, Ordering::Release);
        *self.pause_cmd.lock().unwrap() = Some(cmd);
    }

    fn wait_paused(&self) -> Vec<u8> {
        let g = self.state.lock().unwrap();
        let (g, _) = self
            .cv
            .wait_timeout_while(g, Duration::from_secs(8), |st| !st.0)
            .unwrap();
        assert!(g.0, "timed out waiting for local WAL append pause");
        self.captured_payload.lock().unwrap().clone().unwrap()
    }

    fn release(&self) {
        let mut st = self.state.lock().unwrap();
        st.1 = true;
        self.cv.notify_all();
    }
}

impl DataLog for PauseableLocalLog {
    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        if let Some(&cmd) = payload.first() {
            let matched = {
                let mut armed = self.pause_cmd.lock().unwrap();
                if *armed == Some(cmd) {
                    *armed = None;
                    true
                } else {
                    false
                }
            };
            if matched {
                *self.captured_payload.lock().unwrap() = Some(payload.to_vec());
                let mut st = self.state.lock().unwrap();
                st.0 = true;
                self.cv.notify_all();
                let _ = self
                    .cv
                    .wait_timeout_while(st, Duration::from_secs(8), |s| !s.1)
                    .unwrap();
                if self.fail_on_resume.swap(false, Ordering::AcqRel) {
                    return Err(DataError::Io("injected local WAL append error".into()));
                }
            }
        }
        self.inner.append(payload)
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

    fn advance_leader_term(&self, term: LeaderTerm) -> Result<LeaderTerm, DataError> {
        self.inner.advance_leader_term(term)
    }

    fn last_index(&self) -> u64 {
        self.inner.last_index()
    }

    fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
        self.inner.compact_up_to(up_to_index)
    }

    fn flush(&self) -> Result<(), DataError> {
        self.inner.flush()
    }
}

// ---------------------------------------------------------------------------
// Test 1 (#2184): Same-term heartbeat vs reaper session expiry (replicated + local)
// ---------------------------------------------------------------------------

#[test]
fn same_term_heartbeat_vs_reaper_expiry_replicated_and_local() {
    // (a) Replicated log: heartbeat validated before expiry is paused at WAL_CMD_SESSION_HEARTBEAT
    // commit while clock advances to original expiry and tick_reaper runs in the same term.
    // Once heartbeat succeeds, tick_reaper must NOT close the renewed session.
    {
        let log = Arc::new(ReplicatedScheduleLog::new());
        let (server, mut c) = start_replicated(Arc::clone(&log));

        let (sid, exp0) = c.open_session(5_000, "hb-vs-reaper").unwrap();
        assert_eq!(exp0, 6_000);
        let oid = c
            .create_or_open(&CreateOrOpenReq::ephemeral(
                ObjectKind::Counter,
                "test",
                sid,
            ))
            .unwrap()
            .object_id;

        // Still active (5_900 < 6_000).
        log.clock_ms.store(5_900, Ordering::Release);
        log.arm_pause(WAL_CMD_SESSION_HEARTBEAT);

        let mut hb_client = connect_client(&server);
        let hb_thread = thread::spawn(move || hb_client.heartbeat_session(sid, 10_000));
        log.wait_paused();

        // Advance clock to original expiry while heartbeat is paused before commit/set_expiry.
        log.clock_ms.store(6_000, Ordering::Release);
        let svc_for_reaper = Arc::clone(server.service());
        let reaper_thread = thread::spawn(move || svc_for_reaper.tick_reaper());

        // Reaper must block behind the in-flight heartbeat rather than closing `sid` out from under it.
        thread::sleep(Duration::from_millis(50));
        assert!(
            !reaper_thread.is_finished(),
            "tick_reaper must serialize behind an in-flight session heartbeat"
        );

        log.release_pause();
        let renewed_exp = join_bounded(hb_thread).unwrap();
        assert_eq!(renewed_exp, 15_900);
        join_bounded(reaper_thread);

        // Session and its ephemeral object must remain alive live.
        assert!(c.heartbeat_session(sid, 10_000).unwrap() >= 15_900);
        assert_eq!(c.counter_get(oid, false).unwrap(), 0);
        // No WAL_CMD_SESSION_CLOSE may have been appended for `sid`.
        assert!(
            !log.snapshot_records()
                .iter()
                .any(|e| e.payload.first() == Some(&WAL_CMD_SESSION_CLOSE)),
            "reaper must not append WAL_CMD_SESSION_CLOSE after heartbeat renewed the session"
        );

        // Replay into a fresh service at t=6_000: session and object must still be alive.
        let (_replay_srv, mut rc) = replay_replicated_log(log.snapshot_records(), 6_000);
        assert!(rc.heartbeat_session(sid, 10_000).unwrap() >= 15_900);
        assert_eq!(rc.counter_get(oid, false).unwrap(), 0);
    }

    // (b) Local log: two fenced sessions due at t=6_000. Reaper collects both in expired_ids(6_000),
    // pauses while closing the first. A heartbeat for the second session arrives while the first is
    // closing: with the fix, either heartbeat wins and tick_reaper re-checks expiry and spares the
    // renewed session, or tick_reaper closes it first and heartbeat returns NotFound. Heartbeat
    // must NEVER return Ok and then have tick_reaper close the session!
    {
        let log = Arc::new(PauseableLocalLog::new(LocalWalDataLog::in_memory()));
        let clock = Arc::new(ManualClock::new(1_000));
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                Arc::clone(&log) as Arc<dyn DataLog>,
                Arc::new(MemoryStore::new()),
                Arc::clone(&clock) as Arc<dyn Clock>,
            )
            .unwrap(),
        );
        svc.start_serving().unwrap();
        let server = DataServer::bind(ListenEndpoint::parse("127.0.0.1:0").unwrap(), svc)
            .unwrap()
            .spawn();
        let mut c = connect_client(&server);

        let (s1, _) = c
            .session_open_fenced(5_000, JobId::new(1, 101), 1, 1)
            .unwrap();
        let (s2, _) = c
            .session_open_fenced(5_000, JobId::new(1, 102), 1, 1)
            .unwrap();
        let o1 = c
            .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Counter, "test", s1))
            .unwrap()
            .object_id;
        let o2 = c
            .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Counter, "test", s2))
            .unwrap()
            .object_id;

        clock.set_ms(6_000);
        log.arm(WAL_CMD_SESSION_CLOSE, false);

        let svc_reaper = Arc::clone(server.service());
        let reaper_thread = thread::spawn(move || svc_reaper.tick_reaper());
        let closed_payload = log.wait_paused();
        let first_sid = u64::from_le_bytes(closed_payload[1..9].try_into().unwrap());
        let (other_sid, other_oid) = if first_sid == s1 { (s2, o2) } else { (s1, o1) };

        // Set clock back to 5_900 so a heartbeat for `other_sid` would validate if it enters
        // before `other_sid` is closed.
        clock.set_ms(5_900);
        let mut hb_client = connect_client(&server);
        let hb_thread = thread::spawn(move || hb_client.heartbeat_session(other_sid, 10_000));

        // With session_lifecycle_gate held by tick_reaper's close of `first_sid`, heartbeat for
        // `other_sid` must block until `first_sid` finishes rather than succeeding while the
        // reaper's stale expired list is still about to close `other_sid`.
        thread::sleep(Duration::from_millis(50));
        assert!(
            !hb_thread.is_finished(),
            "local heartbeat must serialize with tick_reaper session expiry"
        );

        log.release();
        let hb_res = join_bounded(hb_thread);
        join_bounded(reaper_thread);

        match hb_res {
            Ok(exp) => {
                assert!(exp > 6_000);
                // If heartbeat succeeded, the session and its object MUST still be alive!
                assert_eq!(c.counter_get(other_oid, false).unwrap(), 0);
                assert!(c.heartbeat_session(other_sid, 10_000).is_ok());
            }
            Err(DataError::NotFound(_)) => {
                // If reaper closed `other_sid` first, heartbeat failed with NotFound and the
                // object is consistently gone.
                assert!(matches!(
                    c.counter_get(other_oid, false),
                    Err(DataError::NotFound(_))
                ));
            }
            Err(other) => panic!("unexpected heartbeat error: {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Test 2 (#2184): Session ID not reused across recover_leadership
// ---------------------------------------------------------------------------

#[test]
fn session_id_not_reused_across_recover_leadership() {
    let log = Arc::new(ReplicatedScheduleLog::new());
    let (server, mut c) = start_replicated(Arc::clone(&log));

    // Take a snapshot before any sessions exist (snapshot has next_session_id = 1).
    let snap_idx = log.last_index();
    let snap_bytes = server
        .service()
        .encode_snapshot(snap_idx, log.leader_term())
        .unwrap();
    log.set_snapshot(snap_idx, snap_bytes);

    // (a) Pause ordinary SessionOpen after ID allocation (sid1 = 1) before commit.
    log.arm_pause(WAL_CMD_SESSION_OPEN);
    let mut c1 = connect_client(&server);
    let open1 = thread::spawn(move || c1.open_session(60_000, "first"));
    log.wait_paused();

    // Forced snapshot replacement via recover_leadership must NOT reset next_session_id below 2.
    server.service().recover_leadership().unwrap();

    // Open a second session while the first is still paused.
    let (sid2, _) = c.open_session(60_000, "second").unwrap();
    log.release_pause();
    let (sid1, _) = join_bounded(open1).unwrap();

    assert!(
        sid2 > sid1,
        "second session ID ({sid2}) must be strictly greater than in-flight first ({sid1})"
    );
    assert!(c.heartbeat_session(sid1, 60_000).is_ok());
    assert!(c.heartbeat_session(sid2, 60_000).is_ok());

    // Replay into a fresh service: both sessions exist distinctly.
    let (_replay_srv, mut rc) = replay_replicated_log(log.snapshot_records(), log.clock_now());
    assert!(rc.heartbeat_session(sid1, 60_000).is_ok());
    assert!(rc.heartbeat_session(sid2, 60_000).is_ok());

    // (b) Same floor guarantee when SessionOpenFenced reserves an ID and its commit times out
    // before a snapshot replacement via recover_leadership().
    let snap_idx2 = log.last_index();
    let snap_bytes2 = server
        .service()
        .encode_snapshot(snap_idx2, log.leader_term())
        .unwrap();
    log.set_snapshot(snap_idx2, snap_bytes2);

    log.timeout_after_append.store(true, Ordering::Release);
    assert!(matches!(
        c.session_open_fenced(60_000, JobId::new(2, 55), 1, 1),
        Err(DataError::Timeout(_))
    ));
    // Extract the session ID that SessionOpenFenced reserved and appended before timing out.
    let sid_fenced = {
        let recs = log.snapshot_records();
        let last = recs.last().unwrap();
        assert_eq!(last.payload[0], WAL_CMD_SESSION_OPEN_FENCED);
        u64::from_le_bytes(last.payload[1..9].try_into().unwrap())
    };
    // Remove the timed-out record from the log so recover_leadership() restores only the earlier
    // snapshot (which predates sid_fenced).
    log.records.lock().unwrap().pop();
    server.service().recover_leadership().unwrap();

    let (sid_after, _) = c.open_session(60_000, "after-fenced").unwrap();
    assert!(
        sid_after > sid_fenced,
        "session opened after recover_leadership ({sid_after}) must exceed reserved fenced session ({sid_fenced})"
    );
}

// ---------------------------------------------------------------------------
// Test 3 (#2261 item 2): Delayed session close does not unlink reused object ID
// ---------------------------------------------------------------------------

#[test]
fn delayed_session_close_does_not_unlink_reused_object_id() {
    // Build a snapshot containing two NAMED objects at object IDs 1 and 2.
    let snap_bytes = {
        let snap_svc = DataService::open(
            DataServiceConfig::default(),
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(ManualClock::new(1_000)),
        )
        .unwrap();
        snap_svc.start_serving().unwrap();
        let o1 = snap_svc
            .create_or_open_internal(CreateOrOpenReq::named(
                ObjectKind::Counter,
                "ns",
                "survivor-1",
            ))
            .unwrap()
            .object_id;
        let o2 = snap_svc
            .create_or_open_internal(CreateOrOpenReq::named(
                ObjectKind::Counter,
                "ns",
                "survivor-2",
            ))
            .unwrap()
            .object_id;
        assert_eq!((o1, o2), (1, 2));
        snap_svc.encode_snapshot(0, LeaderTerm(1)).unwrap()
    };

    // On the live service, open session s1 with two durable ephemeral objects at IDs 1 and 2.
    let log = Arc::new(PauseableLocalLog::new(LocalWalDataLog::in_memory()));
    let clock = Arc::new(ManualClock::new(1_000));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::clone(&log) as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap(),
    );
    svc.start_serving().unwrap();
    let server = DataServer::bind(ListenEndpoint::parse("127.0.0.1:0").unwrap(), svc)
        .unwrap()
        .spawn();
    let mut c = connect_client(&server);

    let (s1, _) = c.open_session(60_000, "ephemeral-owner").unwrap();
    let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "ns", s1);
    req.durable_default = true;
    let oid1 = c.create_or_open(&req).unwrap().object_id;
    let oid2 = c.create_or_open(&req).unwrap().object_id;
    assert_eq!((oid1, oid2), (1, 2));

    // Pause close_session(s1) while deleting the first of its two ephemeral objects.
    log.arm(WAL_CMD_DELETE_OBJECT, false);
    let mut closer = connect_client(&server);
    let close_thread = thread::spawn(move || closer.close_session(s1));
    let _ = log.wait_paused();

    // Replace the catalog with the snapshot where IDs 1 and 2 are now named objects!
    server.service().restore_snapshot(&snap_bytes).unwrap();

    // Resume close_session(s1): it must NOT delete the reused named objects at IDs 1 and 2.
    log.release();
    let _ = join_bounded(close_thread).unwrap();

    assert_eq!(c.counter_get(1, false).unwrap(), 0);
    assert_eq!(c.counter_get(2, false).unwrap(), 0);
}

// ---------------------------------------------------------------------------
// Test 4 (#2195): Racing ephemeral create vs grant raise / fenced-session supersession
// ---------------------------------------------------------------------------

#[test]
fn racing_ephemeral_create_vs_grant_raise_and_fenced_supersession() {
    let log = Arc::new(ReplicatedScheduleLog::new());
    let (server, mut c) = start_replicated(Arc::clone(&log));

    let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(7).unwrap());
    let audience = "data.test";
    assert!(server.service().require_grants(
        DataGrantVerifier::new([issuer.active_public_key()]),
        audience
    ));

    // (a) Racing ephemeral create vs fenced-session supersession.
    {
        let job = JobId::new(3, 71);
        let (sid1, _) = c.session_open_fenced(60_000, job, 1, 1).unwrap();
        log.arm_pause(WAL_CMD_CREATE_OBJECT);

        let mut creator = connect_client(&server);
        let create_thread = thread::spawn(move || {
            creator.create_or_open(&CreateOrOpenReq::ephemeral(
                ObjectKind::Counter,
                "test",
                sid1,
            ))
        });
        log.wait_paused();

        let mut superseder = connect_client(&server);
        let supersede_thread =
            thread::spawn(move || superseder.session_open_fenced(60_000, job, 1, 2));

        thread::sleep(Duration::from_millis(50));
        assert!(
            !supersede_thread.is_finished(),
            "SessionOpenFenced must serialize behind an in-flight session-bound CREATE"
        );

        log.release_pause();
        let oid = join_bounded(create_thread).unwrap().object_id;
        let (_sid2, _) = join_bounded(supersede_thread).unwrap();

        assert!(matches!(
            c.counter_get(oid, false),
            Err(DataError::NotFound(_))
        ));
        server.service().recover_leadership().unwrap();
        assert!(matches!(
            c.counter_get(oid, false),
            Err(DataError::NotFound(_))
        ));
        let (_replay_srv, mut rc) = replay_replicated_log(log.snapshot_records(), log.clock_now());
        assert!(matches!(
            rc.counter_get(oid, false),
            Err(DataError::NotFound(_))
        ));
    }

    // (b) Racing ephemeral create vs grant fence raise (`verify_grant` / `admit_grant`).
    {
        let job = JobId::new(3, 72);
        let (sid1, _) = c.session_open_fenced(60_000, job, 1, 1).unwrap();
        log.arm_pause(WAL_CMD_CREATE_OBJECT);

        let mut creator = connect_client(&server);
        let create_thread = thread::spawn(move || {
            creator.create_or_open(&CreateOrOpenReq::ephemeral(
                ObjectKind::Counter,
                "test",
                sid1,
            ))
        });
        log.wait_paused();

        let holder = "spiffe://rvisor.test/worker/1";
        let now_ms = log.clock_now();
        let grant = DataGrant {
            kid: 7,
            job_id: job,
            incarnation: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(2),
            worker_id: 9,
            not_after_unix_ms: now_ms + 60_000,
            ephemeral_kinds: 0,
            namespace: "test".into(),
            audience: audience.into(),
            holder: holder.into(),
            entries: Vec::new(),
        };
        let signed = issuer.issue(&grant).unwrap();
        let svc_grant = Arc::clone(server.service());
        let grant_thread = thread::spawn(move || svc_grant.verify_grant(&signed, holder));

        thread::sleep(Duration::from_millis(50));
        assert!(
            !grant_thread.is_finished(),
            "admit_grant fence raise must serialize behind an in-flight session-bound CREATE"
        );

        log.release_pause();
        let oid = join_bounded(create_thread).unwrap().object_id;
        join_bounded(grant_thread).unwrap();

        assert!(matches!(
            c.counter_get(oid, false),
            Err(DataError::NotFound(_))
        ));
        server.service().recover_leadership().unwrap();
        assert!(matches!(
            c.counter_get(oid, false),
            Err(DataError::NotFound(_))
        ));
        let (_replay_srv, mut rc) = replay_replicated_log(log.snapshot_records(), log.clock_now());
        assert!(matches!(
            rc.counter_get(oid, false),
            Err(DataError::NotFound(_))
        ));
    }
}

// ---------------------------------------------------------------------------
// Test 5 (#2195): Local-WAL burst writes on revoked fenced-session object get NotFound
// ---------------------------------------------------------------------------

fn encode_frame(opcode: Opcode, flags: u16, stream_id: u64, payload: &[u8]) -> Vec<u8> {
    let hdr = FrameHeader::request(opcode, flags, stream_id, payload.len() as u32);
    let mut buf = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    buf.extend_from_slice(&hdr.encode());
    buf.extend_from_slice(payload);
    buf
}

fn read_response_status(stream: &mut TcpStream) -> u16 {
    let mut hdr_buf = [0u8; FRAME_HEADER_LEN];
    stream.read_exact(&mut hdr_buf).unwrap();
    let hdr = RawFrameHeader::decode(&hdr_buf);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    if !payload.is_empty() {
        stream.read_exact(&mut payload).unwrap();
    }
    hdr.status
}

#[test]
fn local_wal_burst_on_revoked_fenced_session_object_gets_not_found() {
    let dir = TempDir::new("burst-revoked");
    let wal_dir = &dir.path;
    let clock = Arc::new(ManualClock::new(1_000));
    let mut created_oids = Vec::new();

    {
        let local_wal = LocalWalDataLog::open(wal_dir, DurabilityMode::WalBuffered).unwrap();
        let log = Arc::new(PauseableLocalLog::new(local_wal));
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                Arc::clone(&log) as Arc<dyn DataLog>,
                Arc::new(MemoryStore::new()),
                Arc::clone(&clock) as Arc<dyn Clock>,
            )
            .unwrap(),
        );
        svc.start_serving().unwrap();
        let server = DataServer::bind(ListenEndpoint::parse("127.0.0.1:0").unwrap(), svc)
            .unwrap()
            .spawn();
        let mut c = connect_client(&server);

        #[derive(Copy, Clone)]
        enum BurstKind {
            CounterAdd,
            DictPut,
            DictDelete,
            RingAppend,
            QueuePut,
        }

        let cases = [
            (BurstKind::CounterAdd, ObjectKind::Counter, 1u64),
            (BurstKind::DictPut, ObjectKind::Dict, 2u64),
            (BurstKind::DictDelete, ObjectKind::Dict, 3u64),
            (BurstKind::RingAppend, ObjectKind::Ring, 4u64),
            (BurstKind::QueuePut, ObjectKind::Queue, 5u64),
        ];

        for (burst_kind, obj_kind, job_seq) in cases {
            let job = JobId::new(4, job_seq);
            let (sid1, _) = c.session_open_fenced(60_000, job, 1, 1).unwrap();
            let mut req = CreateOrOpenReq::ephemeral(obj_kind, "test", sid1);
            req.durable_default = false;
            let oid = c.create_or_open(&req).unwrap().object_id;
            created_oids.push((oid, obj_kind));

            // For DictDelete, seed non-durable keys so the object remains unlogged in the WAL.
            if matches!(burst_kind, BurstKind::DictDelete) {
                c.dict_put(oid, &[("h", "v"), ("k1", "v1"), ("k2", "v2")], false)
                    .unwrap();
            }

            // Hold entry.durable_gate via a separate durable write paused before WAL_CMD_CREATE_OBJECT
            // commits, and configure it to fail on resume so the object stays unlogged in the WAL.
            log.arm(WAL_CMD_CREATE_OBJECT, true);
            let mut holder_client = connect_client(&server);
            let holder_thread = thread::spawn(move || match burst_kind {
                BurstKind::CounterAdd => holder_client.counter_add(oid, 1, true).map(drop),
                BurstKind::DictPut => holder_client.dict_put(oid, &[("h", "v")], true).map(drop),
                BurstKind::DictDelete => holder_client.dict_delete(oid, &["h"], true).map(drop),
                BurstKind::RingAppend => holder_client
                    .ring_append_batch(oid, &[b"h".as_slice()], true)
                    .map(drop),
                BurstKind::QueuePut => holder_client
                    .queue_put_batch(oid, &[b"h".as_slice()], true)
                    .map(drop),
            });
            let _ = log.wait_paused();

            // Send a 2-frame local-WAL burst in a single TCP write so DataServer dispatches both
            // through `dispatch_durable_burst` (preparing both against `oid` while still in catalog,
            // then blocking at `burst_gate`).
            let make_payload = |idx: u8| -> (Opcode, Vec<u8>) {
                let mut w = BinWriter::with_capacity(64);
                match burst_kind {
                    BurstKind::CounterAdd => {
                        w.write_u64(oid);
                        w.write_i64(1);
                        (Opcode::CounterAdd, w.into_vec())
                    }
                    BurstKind::DictPut => {
                        w.write_u64(oid);
                        w.write_u32(1);
                        w.write_bytes(format!("k{idx}").as_bytes());
                        w.write_bytes(b"val");
                        (Opcode::DictPut, w.into_vec())
                    }
                    BurstKind::DictDelete => {
                        w.write_u64(oid);
                        w.write_u32(1);
                        w.write_bytes(format!("k{idx}").as_bytes());
                        (Opcode::DictDelete, w.into_vec())
                    }
                    BurstKind::RingAppend => {
                        w.write_u64(oid);
                        w.write_u32(1);
                        w.write_bytes(format!("r{idx}").as_bytes());
                        (Opcode::RingAppend, w.into_vec())
                    }
                    BurstKind::QueuePut => {
                        w.write_u64(oid);
                        w.write_u64(0);
                        w.write_u32(1);
                        w.write_bytes(format!("q{idx}").as_bytes());
                        (Opcode::QueuePut, w.into_vec())
                    }
                }
            };
            let (op1, p1) = make_payload(1);
            let (op2, p2) = make_payload(2);
            let mut burst_bytes = encode_frame(op1, FLAG_DURABLE, 1, &p1);
            burst_bytes.extend_from_slice(&encode_frame(op2, FLAG_DURABLE, 2, &p2));

            let addr = server.bound_addr().to_string();
            let sent = Arc::new(AtomicBool::new(false));
            let sent_flag = Arc::clone(&sent);
            let burst_thread = thread::spawn(move || {
                let mut stream = TcpStream::connect(&addr).unwrap();
                stream.set_nodelay(true).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(8)))
                    .unwrap();
                stream.write_all(&burst_bytes).unwrap();
                stream.flush().unwrap();
                sent_flag.store(true, Ordering::Release);
                let s1 = read_response_status(&mut stream);
                let s2 = read_response_status(&mut stream);
                (s1, s2)
            });
            wait_for(&sent);
            // Give the server thread time to prepare both burst frames and park on durable_gate.
            thread::sleep(Duration::from_millis(50));

            // Revoke the fenced session with epoch 2 (retires `oid` as Deleted).
            let (_sid2, _) = c.session_open_fenced(60_000, job, 1, 2).unwrap();

            // Release the gate holder (fails with injected WAL error, leaving `oid` unlogged).
            log.release();
            let holder_err = join_bounded(holder_thread).unwrap_err();
            assert!(
                matches!(holder_err, DataError::Io(_) | DataError::InternalError(_)),
                "expected injected WAL error, got {holder_err:?}"
            );

            let (st1, st2) = join_bounded(burst_thread);
            assert_eq!(
                st1,
                StatusCode::NotFound as u16,
                "burst frame 1 must get NotFound"
            );
            assert_eq!(
                st2,
                StatusCode::NotFound as u16,
                "burst frame 2 must get NotFound"
            );
            assert!(matches!(c.delete_object(oid), Ok(false)));
        }
    }

    // Reopen the local WAL from disk: none of the revoked objects may exist after recovery.
    let reopened_wal =
        Arc::new(LocalWalDataLog::open(wal_dir, DurabilityMode::WalBuffered).unwrap());
    let reopened_svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            reopened_wal,
            Arc::new(MemoryStore::new()),
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap(),
    );
    reopened_svc.start_serving().unwrap();
    let reopened_srv =
        DataServer::bind(ListenEndpoint::parse("127.0.0.1:0").unwrap(), reopened_svc)
            .unwrap()
            .spawn();
    let mut rc = connect_client(&reopened_srv);
    for (oid, kind) in created_oids {
        match kind {
            ObjectKind::Counter => assert!(matches!(
                rc.counter_get(oid, false),
                Err(DataError::NotFound(_))
            )),
            ObjectKind::Dict => assert!(matches!(
                rc.dict_get(oid, &["k1"], false),
                Err(DataError::NotFound(_))
            )),
            ObjectKind::Ring => assert!(matches!(rc.ring_stats(oid), Err(DataError::NotFound(_)))),
            ObjectKind::Queue => {
                assert!(matches!(rc.queue_stats(oid), Err(DataError::NotFound(_))))
            }
            other => panic!("unexpected kind {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Test 6 (#2195): Replicated anonymous create + guessed-ID add + session close
// ---------------------------------------------------------------------------

#[test]
fn replicated_anonymous_create_guessed_id_add_and_close_never_diverges() {
    // (a) Publisher paused at WAL_CMD_CREATE_OBJECT with TimeoutAfterAppend while a guessed-ID
    // durable CounterAdd and CloseSession race: CloseSession is serialized behind the publisher
    // so SESSION_CLOSE always follows CREATE, the guessed-ID add is rejected instead of appending
    // a duplicate CREATE after CLOSE, and leader + follower agree on NotFound.
    {
        let log = Arc::new(ReplicatedScheduleLog::new());
        let (server, mut c) = start_replicated(Arc::clone(&log));

        let (sid, _) = c.open_session(60_000, "anon-create-race").unwrap();
        let predicted_oid = 1u64;

        log.arm_pause(WAL_CMD_CREATE_OBJECT);
        log.timeout_after_append.store(true, Ordering::Release);

        let mut pub_client = connect_client(&server);
        let pub_thread = thread::spawn(move || {
            pub_client.create_or_open(&CreateOrOpenReq::ephemeral(
                ObjectKind::Counter,
                "test",
                sid,
            ))
        });
        log.wait_paused();

        // Another caller guesses `predicted_oid = 1` and sends a durable CounterAdd.
        let mut adder = connect_client(&server);
        let add_thread = thread::spawn(move || adder.counter_add(predicted_oid, 1, true));

        // CloseSession arrives concurrently and must wait for the publisher's lifecycle gate.
        let mut closer = connect_client(&server);
        let close_thread = thread::spawn(move || closer.close_session(sid));

        thread::sleep(Duration::from_millis(50));
        assert!(
            !close_thread.is_finished(),
            "CloseSession must serialize behind an in-flight anonymous session-bound CREATE"
        );

        log.release_pause();
        assert!(matches!(
            join_bounded(pub_thread),
            Err(DataError::Timeout(_))
        ));
        assert!(matches!(
            join_bounded(add_thread),
            Err(DataError::NotFound(_) | DataError::NotLeader { .. })
        ));
        join_bounded(close_thread).unwrap();

        // Leader and follower (replaying the exact committed log) must agree on NotFound.
        assert!(matches!(
            c.counter_get(predicted_oid, false),
            Err(DataError::NotFound(_))
        ));
        let records = log.snapshot_records();
        let create_indices: Vec<u64> = records
            .iter()
            .filter(|e| e.payload.first() == Some(&WAL_CMD_CREATE_OBJECT))
            .map(|e| e.index)
            .collect();
        let close_indices: Vec<u64> = records
            .iter()
            .filter(|e| e.payload.first() == Some(&WAL_CMD_SESSION_CLOSE))
            .map(|e| e.index)
            .collect();
        assert_eq!(create_indices.len(), 1);
        assert_eq!(close_indices.len(), 1);
        assert!(
            create_indices[0] < close_indices[0],
            "log must never contain CREATE after SESSION_CLOSE"
        );

        let (_follower_srv, mut fc) = replay_replicated_log(records, log.clock_now());
        assert!(matches!(
            fc.counter_get(predicted_oid, false),
            Err(DataError::NotFound(_))
        ));
    }

    // (b) Explicit replay control: even if a replicated log contains CREATE, SESSION_CLOSE, CREATE
    // for the same session-bound object ID, strict replicated replay rejects the trailing CREATE
    // so a follower never diverges with a resurrected counter.
    {
        let log = Arc::new(ReplicatedScheduleLog::new());
        let (_leader_srv, mut c) = start_replicated(Arc::clone(&log));

        let (sid, _) = c.open_session(60_000, "dup-create-replay").unwrap();
        let oid = c
            .create_or_open(&CreateOrOpenReq::ephemeral(
                ObjectKind::Counter,
                "test",
                sid,
            ))
            .unwrap()
            .object_id;
        assert_eq!(c.close_session(sid).unwrap(), 1);

        // Append a synthetic trailing CREATE for the already-closed session.
        let mut req = CreateOrOpenReq::ephemeral(ObjectKind::Counter, "test", sid);
        req.home_region = DataServiceConfig::default().region_name;
        let mut dup_create = BinWriter::with_capacity(128);
        dup_create.write_u8(WAL_CMD_CREATE_OBJECT);
        dup_create.write_u64(oid);
        req.encode(&mut dup_create);
        dup_create.write_u128(0);
        dup_create.write_u128(0);
        log.push_raw(dup_create.into_vec());

        let (_follower_srv, mut fc) =
            replay_replicated_log(log.snapshot_records(), log.clock_now());
        assert!(
            matches!(fc.counter_get(oid, false), Err(DataError::NotFound(_))),
            "replicated follower must reject CREATE after SESSION_CLOSE"
        );
    }
}
