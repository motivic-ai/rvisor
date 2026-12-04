#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! Black-box tests of the `bare` runtime: a real process supervised by a real `rvisor-worker`
//! against a mock control plane, with no warden.
//!
//! Nothing a test starts outlives it: dropping its [`Stack`] stops every job through its
//! supervisor's control socket (which kills the job's process group) and then kills the worker.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process, kill_process_group};
use rvisor_blob::{BlobStore, ColdBootOptions, ColdBootSpec, LocalDirStore};
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobId, DEFAULT_FRAME_VERSION, ExitReason, ExitRecord, FrameHeader,
    JobId, JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseRenewResponse, LeaseTerm,
    PROTOCOL_VERSION, PlacementEpoch, ReadyOutcome, RefusalReason, SnapshotMode, SnapshotParts,
    SnapshotRequest, SnapshotStatus, SpawnBatch, SpawnItem, SpawnMode, SpawnSource,
    TerminateRequest, TerminateStatus, WardenControlMessage, WardenTerminate, WorkerMessage,
};
use rvisor_warden_control::ExitJournal;

/// Traps SIGTERM to exit 42, so an `Exited(42)` record proves SIGTERM reached the job.
const LEADER: &str = "echo $$ > pid; trap 'exit 42' TERM; while :; do sleep 0.02; done";

/// [`LEADER`] after leaving a helper that ignores SIGTERM and outlasts every test, which only
/// the kill of the job's process group can stop.
const SCRIPT: &str = "(trap '' TERM; exec sleep 60) & echo $! > helper; \
                      echo $$ > pid; trap 'exit 42' TERM; while :; do sleep 0.02; done";

const STOP_WAIT: Duration = Duration::from_secs(3);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// One worker with its blob and journal directories and a mock control plane.
struct Stack {
    worker: Option<Child>,
    cp: TcpListener,
    store: LocalDirStore,
    image: BlobId,
    spec: BlobId,
    tmp: TempDir,
}

impl Drop for Stack {
    fn drop(&mut self) {
        // Jobs first, while their supervisors can still kill the process groups; a supervisor
        // outlives its worker, so this also covers a worker the test crashed.
        if let Ok(entries) = fs::read_dir(self.journal_dir()) {
            for sock in entries.flatten().map(|e| e.path()) {
                if sock.extension().is_some_and(|ext| ext == "sock") {
                    stop_supervisor(&sock);
                }
            }
        }
        // The worker leads a process group of its own, which a supervisor that has not
        // finished is still in. The unreaped `Child` keeps the group id ours.
        if let Some(mut worker) = self.worker.take() {
            let _ = kill_process_group(Pid::from_child(&worker), Signal::KILL);
            let _ = worker.wait();
        }
    }
}

/// Tell the supervisor behind `sock` to kill its job (`Terminate(0)`) and wait until it is gone.
fn stop_supervisor(sock: &Path) {
    let Ok(mut conn) = UnixStream::connect(sock) else {
        return;
    };
    let terminate = WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 });
    let _ = conn.write_all(&terminate.encode_frame(1).unwrap());
    // It answers with the exit record and closes once the job's group is dead.
    let _ = conn.set_read_timeout(Some(STOP_WAIT));
    let mut reply = [0u8; 256];
    while matches!(conn.read(&mut reply), Ok(n) if n > 0) {}
    drop(conn);
    if wait_until(STOP_WAIT, || (!sock.exists()).then_some(())).is_none() {
        eprintln!("bare supervisor at {} did not stop", sock.display());
    }
}

impl Stack {
    fn new(prefix: &str) -> Self {
        Self::with_script(prefix, SCRIPT)
    }

    fn with_script(prefix: &str, script: &str) -> Self {
        let tmp = TempDir::new(prefix);
        let store = LocalDirStore::open(tmp.0.join("blobs")).expect("open blob dir");
        let (image, _) = store
            .put_data(&fs::read("/bin/sh").expect("read /bin/sh"))
            .expect("put image");
        let cp = TcpListener::bind("127.0.0.1:0").expect("bind mock control plane");
        let mut stack = Self {
            worker: None,
            cp,
            store,
            image,
            spec: BlobId::ZERO,
            tmp,
        };
        stack.spec = stack.put_spec(image, script, "PATH=/usr/bin:/bin");
        stack
    }

    fn put_spec(&self, image: BlobId, script: &str, env: &str) -> BlobId {
        self.store
            .put_cold_boot_spec(&ColdBootSpec {
                image,
                argv: vec!["sh".into(), "-c".into(), script.into()],
                env: vec![env.into()],
                tty: false,
                options: Default::default(),
            })
            .expect("put spec")
            .0
    }

    fn journal_dir(&self) -> PathBuf {
        self.tmp.0.join("journal")
    }

    /// The worker's `--listen` address, once it has written it.
    fn listen_addr(&self) -> SocketAddr {
        wait_until(Duration::from_secs(5), || {
            fs::read_to_string(self.tmp.0.join("worker.addr"))
                .ok()
                .and_then(|s| s.trim().parse().ok())
        })
        .expect("worker wrote its --listen address")
    }

    /// SIGKILL the worker alone and reap it, as a crash would: its jobs keep running.
    fn crash_worker(&mut self) {
        let mut worker = self.worker.take().expect("a worker is running");
        let _ = worker.kill();
        let _ = worker.wait();
    }

    fn start_worker(&mut self) {
        assert!(
            self.worker.is_none(),
            "the previous worker is still running"
        );
        let child = Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
            .arg("--control-plane")
            .arg(self.cp.local_addr().unwrap().to_string())
            .args(["--listen", "127.0.0.1:0", "--blob-dir"])
            .arg(self.tmp.0.join("blobs"))
            .arg("--journal-dir")
            .arg(self.journal_dir())
            .arg("--warden-bin")
            .arg(self.tmp.0.join("no-warden"))
            .arg("--addr-file")
            .arg(self.tmp.0.join("worker.addr"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .process_group(0)
            .spawn()
            .expect("spawn worker");
        self.worker = Some(child);
    }

    fn join(&self, lease_term: u64, lease_ms: u64, margin_ms: u64) -> TcpStream {
        self.cp.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut conn = loop {
            match self.cp.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(e) => panic!("worker did not connect: {e}"),
            }
        };
        conn.set_nonblocking(false).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (corr, msg) = read_msg(&mut conn).expect("join request");
        assert!(matches!(msg, WorkerMessage::JoinRequest(_)), "{msg:?}");
        send(
            &mut conn,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 7,
                lease_term: LeaseTerm(lease_term),
                lease_duration_ms: lease_ms,
                fence_margin_ms: margin_ms,
                tunnel_key: [0x24; 32],
                telemetry_interval_ms: 500,
            }),
            corr,
        );
        conn
    }

    fn item(&self, seq: u64) -> SpawnItem {
        SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: [seq as u8; 16],
            job_id: JobId::new(1, seq),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            source: SpawnSource::Bare { spec: self.spec },
            mode: SpawnMode::Clone,
            runtime: JobRuntime::Bare,
            limits: JobLimits {
                cpu_millis: 100,
                memory_mib: 64,
            },
            deadline_unix_ms: 4_000_000_000_000,
            tenant_id: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
        }
    }

    /// Job directory, exit journal and control socket of `item`.
    fn paths(&self, item: &SpawnItem) -> (PathBuf, PathBuf, PathBuf) {
        let tag = format!(
            "{:x}-{:x}-{:x}-{:x}",
            item.job_id.shard, item.job_id.sequence, item.attempt.0, item.epoch.0
        );
        let dir = self.journal_dir();
        (
            dir.join(format!("s-{tag}.d")),
            dir.join(format!("s-{tag}.exit")),
            dir.join(format!("s-{tag}.sock")),
        )
    }

    /// Wait for the job's supervisor to finish and remove its socket.
    fn wait_supervisor_gone(&self, item: &SpawnItem) {
        let sock = self.paths(item).2;
        assert!(wait_until(Duration::from_secs(3), || (!sock.exists()).then_some(())).is_some());
    }

    /// Spawn `item` as a bare job, wait for it to be ready, and return the job's PID.
    fn spawn_ready(&self, conn: &mut TcpStream, item: SpawnItem, lease_term: u64) -> u32 {
        let outcome = spawn_admitted(conn, item, lease_term);
        assert!(matches!(outcome, ReadyOutcome::Ready { .. }), "{outcome:?}");
        let pid = read_pid(&self.paths(&item).0.join("pid"));
        assert!(alive(pid));
        pid
    }
}

/// Send `item` at leader term 1, require its admission, and return how its start ended.
fn spawn_admitted(conn: &mut TcpStream, item: SpawnItem, lease_term: u64) -> ReadyOutcome {
    send(
        conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(lease_term),
            items: vec![item],
        }),
        11,
    );
    let admit = expect(conn, |m| matches!(m, WorkerMessage::SpawnAdmitReply(_)));
    let WorkerMessage::SpawnAdmitReply(admit) = admit else {
        unreachable!()
    };
    assert_eq!(admit.decision, AdmitDecision::Admitted);
    match expect(conn, |m| matches!(m, WorkerMessage::SpawnReadyEvent(_))) {
        WorkerMessage::SpawnReadyEvent(ready) => ready.outcome,
        _ => unreachable!(),
    }
}

/// Wait for the job to write a pid into `path` (relative paths land in its job directory).
fn read_pid(path: &Path) -> u32 {
    wait_until(Duration::from_secs(5), || {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
    })
    .expect("job wrote a pid into its job directory")
}

/// Send on a session that negotiated [`PROTOCOL_VERSION`], which is what `join` answers.
fn send(conn: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    let frame = msg.encode_frame_with_version(PROTOCOL_VERSION, corr);
    conn.write_all(&frame.unwrap()).expect("write frame");
}

fn read_msg(conn: &mut TcpStream) -> Option<(u64, WorkerMessage)> {
    read_frame(conn).map(|(hdr, msg)| (hdr.correlation_id, msg))
}

fn read_frame(conn: &mut TcpStream) -> Option<(FrameHeader, WorkerMessage)> {
    let mut hdr = [0u8; FrameHeader::WIRE_LEN];
    if let Err(e) = conn.read_exact(&mut hdr) {
        assert!(
            matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
            "read: {e}"
        );
        return None;
    }
    let len = FrameHeader::decode(&hdr).unwrap().payload_len as usize;
    let mut frame = hdr.to_vec();
    frame.resize(FrameHeader::WIRE_LEN + len, 0);
    conn.read_exact(&mut frame[FrameHeader::WIRE_LEN..])
        .expect("read payload");
    Some(WorkerMessage::decode_frame(&frame).expect("decode frame"))
}

/// Read frames, skipping telemetry and lease renewals, until one matches `pred`.
fn expect(conn: &mut TcpStream, pred: impl Fn(&WorkerMessage) -> bool) -> WorkerMessage {
    expect_frame(conn, pred).1
}

fn expect_frame(
    conn: &mut TcpStream,
    pred: impl Fn(&WorkerMessage) -> bool,
) -> (FrameHeader, WorkerMessage) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some((hdr, msg)) = read_frame(conn)
            && pred(&msg)
        {
            return (hdr, msg);
        }
    }
    panic!("expected frame did not arrive");
}

fn expect_exit(conn: &mut TcpStream) -> ExitRecord {
    match expect(conn, |m| matches!(m, WorkerMessage::ExitReport(_))) {
        WorkerMessage::ExitReport(report) => report.record,
        _ => unreachable!(),
    }
}

fn wait_until<T>(timeout: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Whether `pid` is a live (not zombie) process.
fn alive(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rsplit_once(')')
                .map(|(_, rest)| rest.trim_start().to_owned())
        })
        .is_some_and(|rest| !rest.starts_with('Z') && !rest.starts_with('X'))
}

fn wait_dead(pid: u32, timeout: Duration) -> bool {
    wait_until(timeout, || (!alive(pid)).then_some(())).is_some()
}

fn parent_of(pid: u32) -> u32 {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let after_name = stat.rsplit_once(')').unwrap().1;
    after_name
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap()
}

fn terminate_request(item: &SpawnItem, lease_term: u64, leader_term: u64) -> WorkerMessage {
    WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LeaderTerm(leader_term),
        lease_term: LeaseTerm(lease_term),
        job_id: item.job_id,
        epoch: item.epoch,
        grace_ms: 10_000,
    })
}

/// What an unauthenticated peer on the worker's `--listen` port is answered, framed as a caller
/// that negotiated nothing frames it. The answer must be one such a caller reads.
fn peer_terminate(addr: SocketAddr, request: &WorkerMessage) -> TerminateStatus {
    let mut peer = TcpStream::connect(addr).expect("connect to worker --listen");
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    peer.write_all(&request.encode_frame(51).unwrap()).unwrap();
    match read_frame(&mut peer).expect("reply to an inbound TerminateRequest") {
        (hdr, WorkerMessage::TerminateResponse(resp)) => {
            assert_eq!(hdr.version, DEFAULT_FRAME_VERSION);
            resp.status
        }
        (_, other) => panic!("expected TerminateResponse, got {other:?}"),
    }
}

fn terminate(conn: &mut TcpStream, item: &SpawnItem, lease_term: u64) {
    send(conn, &terminate_request(item, lease_term, 1), 21);
    match expect(conn, |m| matches!(m, WorkerMessage::TerminateResponse(_))) {
        WorkerMessage::TerminateResponse(resp) => {
            assert_eq!(resp.status, TerminateStatus::Delivered)
        }
        _ => unreachable!(),
    }
}

fn ack(conn: &mut TcpStream, rec: &ExitRecord) {
    send(
        conn,
        &WorkerMessage::ExitAck {
            job_id: rec.job_id,
            attempt: rec.attempt,
            epoch: rec.epoch,
        },
        31,
    );
}

#[test]
fn bare_job_runs_without_warden_and_terminate_delivers_sigterm_with_one_exit() {
    let mut stack = Stack::new("rvisor-bare-term");
    stack.start_worker();
    let mut conn = stack.join(1, 30_000, 5_000);
    let item = stack.item(1);
    let pid = stack.spawn_ready(&mut conn, item, 1);
    let (job_dir, _, _) = stack.paths(&item);
    assert!(job_dir.join(".rvisor-bare-exe").is_file());
    let helper = read_pid(&job_dir.join("helper"));
    assert!(alive(helper));

    // A bare job has nothing to snapshot: the request is refused, not passed to the supervisor.
    send(
        &mut conn,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: item.job_id,
            epoch: item.epoch,
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FILESYSTEM,
        }),
        15,
    );
    match expect(&mut conn, |m| {
        matches!(m, WorkerMessage::SnapshotResponse(_))
    }) {
        WorkerMessage::SnapshotResponse(resp) => {
            assert_eq!(resp.status, SnapshotStatus::Failed, "{}", resp.message);
            assert_eq!(resp.manifest, BlobId::ZERO);
        }
        _ => unreachable!(),
    }
    assert!(alive(pid));

    terminate(&mut conn, &item, 1);
    let rec = expect_exit(&mut conn);
    assert_eq!(rec.job_id, item.job_id);
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 42));
    assert_eq!(
        (rec.attempt, rec.epoch, rec.worker_id),
        (item.attempt, item.epoch, 7)
    );
    ack(&mut conn, &rec);
    assert!(wait_dead(pid, Duration::from_secs(2)));
    assert!(
        wait_dead(helper, Duration::from_secs(1)),
        "a descendant that ignores SIGTERM survived the job"
    );

    // Exactly once: nothing else is reported for the job after the ack.
    conn.set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let quiet_until = Instant::now() + Duration::from_millis(1_500);
    while Instant::now() < quiet_until {
        if let Some((_, msg)) = read_msg(&mut conn) {
            assert!(
                !matches!(msg, WorkerMessage::ExitReport(_)),
                "second exit report: {msg:?}"
            );
        }
    }
    assert!(!job_dir.exists(), "job directory removed after the exit");
}

#[test]
fn worker_lease_expiry_kills_bare_job() {
    let mut stack = Stack::new("rvisor-bare-fence");
    stack.start_worker();
    // The mock control plane never answers lease renewals.
    let mut conn = stack.join(1, 5_000, 1_000);
    let item = stack.item(2);
    let pid = stack.spawn_ready(&mut conn, item, 1);
    let helper = read_pid(&stack.paths(&item).0.join("helper"));
    assert!(
        wait_dead(pid, Duration::from_secs(10)),
        "bare job still alive after the worker's lease expired"
    );
    assert!(
        wait_dead(helper, Duration::from_secs(1)),
        "a descendant of the job outlived the lease"
    );
    stack.wait_supervisor_gone(&item);
}

/// A self-fence SIGKILLs the supervisor, whose death reaches only the job's leader. The worker
/// therefore has the supervisor kill the job's process group first. The fence here comes from a
/// refused renewal half-way through the lease, so the supervisor's own fence cannot be what
/// kills the helper.
#[test]
fn worker_self_fence_kills_the_whole_process_group_of_a_bare_job() {
    const LEASE_MS: u64 = 7_000;
    const MARGIN_MS: u64 = 1_000;

    let mut stack = Stack::new("rvisor-bare-selffence");
    stack.start_worker();
    let mut conn = stack.join(1, LEASE_MS, MARGIN_MS);
    let granted = Instant::now();
    let item = stack.item(8);
    let pid = stack.spawn_ready(&mut conn, item, 1);
    let helper = read_pid(&stack.paths(&item).0.join("helper"));

    let (renew, _) = expect_frame(&mut conn, |m| {
        matches!(m, WorkerMessage::LeaseRenewRequest(_))
    });
    send(
        &mut conn,
        &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
            worker_id: 7,
            lease_term: LeaseTerm(1),
            lease_duration_ms: LEASE_MS,
            fence_margin_ms: MARGIN_MS,
            accepted: false,
        }),
        renew.correlation_id,
    );
    assert!(
        wait_dead(pid, Duration::from_secs(2)),
        "bare job survived the worker's self-fence"
    );
    assert!(
        wait_dead(helper, Duration::from_secs(1)),
        "a descendant of the job survived the worker's self-fence"
    );
    assert!(
        granted.elapsed() < Duration::from_millis(LEASE_MS - MARGIN_MS),
        "too slow to tell the worker's fence from the supervisor's own"
    );
    stack.wait_supervisor_gone(&item);
}

#[test]
fn bare_job_dies_with_its_supervisor() {
    // No helper: nothing but the leader's parent-death signal is left once the supervisor is
    // SIGKILLed, so a helper would outlive the test.
    let mut stack = Stack::with_script("rvisor-bare-pdeathsig", LEADER);
    stack.start_worker();
    let mut conn = stack.join(1, 30_000, 5_000);
    let item = stack.item(5);
    let pid = stack.spawn_ready(&mut conn, item, 1);

    // The job's parent is the supervisor the worker started for it (not a process found by name).
    let supervisor = Pid::from_raw(parent_of(pid) as i32).unwrap();
    kill_process(supervisor, Signal::KILL).unwrap();
    assert!(
        wait_dead(pid, Duration::from_secs(2)),
        "bare job outlived its SIGKILLed supervisor"
    );
    let rec = expect_exit(&mut conn);
    assert_eq!(rec.job_id, item.job_id);
    assert_ne!(rec.reason, ExitReason::Exited);
    ack(&mut conn, &rec);
}

#[test]
fn bare_job_fences_itself_when_its_worker_dies() {
    let mut stack = Stack::new("rvisor-bare-orphan");
    stack.start_worker();
    let mut conn = stack.join(1, 5_000, 1_000);
    let item = stack.item(3);
    let pid = stack.spawn_ready(&mut conn, item, 1);
    let helper = read_pid(&stack.paths(&item).0.join("helper"));

    stack.crash_worker();
    assert!(
        alive(pid),
        "the job outlives a worker crash until the lease runs out"
    );
    assert!(
        wait_dead(pid, Duration::from_secs(10)),
        "bare job still alive after its lease expired with the worker gone"
    );
    assert!(wait_dead(helper, Duration::from_secs(1)));
    let (_, exit_journal, _) = stack.paths(&item);
    let rec = wait_until(Duration::from_secs(2), || {
        ExitJournal::try_read_file(&exit_journal).ok().flatten()
    })
    .expect("exit journal written for the worker to recover");
    assert_eq!(rec.job_id, item.job_id);
    assert_eq!(rec.reason, ExitReason::Killed);
    stack.wait_supervisor_gone(&item);
}

#[test]
fn restarted_worker_reattaches_bare_job_and_terminates_it() {
    let mut stack = Stack::new("rvisor-bare-reattach");
    stack.start_worker();
    let mut conn = stack.join(1, 30_000, 5_000);
    let item = stack.item(4);
    let pid = stack.spawn_ready(&mut conn, item, 1);

    stack.crash_worker();
    drop(conn);
    stack.start_worker();
    let mut conn = stack.join(2, 30_000, 5_000);
    assert!(alive(pid));

    terminate(&mut conn, &item, 2);
    let rec = expect_exit(&mut conn);
    assert_eq!(rec.job_id, item.job_id);
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 42));
    ack(&mut conn, &rec);
    assert!(wait_dead(pid, Duration::from_secs(2)));
}

#[test]
fn inbound_listen_peer_cannot_spawn_cold_boot_or_bare_jobs() {
    let mut stack = Stack::new("rvisor-bare-inbound");
    stack.start_worker();
    let mut conn = stack.join(1, 30_000, 5_000);

    let bare = stack.item(6);
    let mut cold = stack.item(7);
    cold.source = SpawnSource::ColdBoot { spec: stack.spec };
    cold.runtime = JobRuntime::Rvisor;
    let mut peer = TcpStream::connect(stack.listen_addr()).expect("connect to worker --listen");
    peer.set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    send(
        &mut peer,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![bare, cold],
        }),
        41,
    );

    // Neither item is admitted, refused with a hint, or launched.
    let quiet_until = Instant::now() + Duration::from_millis(800);
    while Instant::now() < quiet_until {
        if let Some((_, msg)) = read_msg(&mut peer) {
            panic!("inbound peer got a reply to SpawnBatch: {msg:?}");
        }
    }
    assert!(
        !stack.paths(&bare).0.exists(),
        "bare job launched from an inbound peer"
    );
    assert!(
        !stack.paths(&cold).2.exists(),
        "warden launched from an inbound peer"
    );

    // The same batch on the worker's own control-plane session is admitted.
    let pid = stack.spawn_ready(&mut conn, bare, 1);
    assert!(alive(pid));
}

/// The one message an inbound peer may send must not let it write worker state or learn the
/// lease term. Before the fix a `TerminateRequest` with the right lease term and
/// `leader_term = u64::MAX` was journalled as the worker's highest leader term, after which the
/// worker refused the real control plane for good, restart included.
#[test]
fn inbound_terminate_cannot_raise_the_leader_term_or_probe_the_lease_term() {
    const LEASE_TERM: u64 = 5;

    let mut stack = Stack::new("rvisor-bare-inbound-term");
    stack.start_worker();
    let mut conn = stack.join(LEASE_TERM, 30_000, 5_000);
    let addr = stack.listen_addr();
    let item = stack.item(9);
    let pid = stack.spawn_ready(&mut conn, item, LEASE_TERM);
    let unknown = stack.item(10);

    // A wrong lease term is answered like an unknown job, so the answer is no oracle.
    assert_eq!(
        peer_terminate(addr, &terminate_request(&item, LEASE_TERM - 1, u64::MAX)),
        TerminateStatus::NotFound
    );
    assert_eq!(
        peer_terminate(addr, &terminate_request(&unknown, LEASE_TERM, u64::MAX)),
        TerminateStatus::NotFound
    );
    assert!(alive(pid));

    // The control plane, still at leader term 1, is not stale: it can place and terminate.
    let second = stack.item(11);
    stack.spawn_ready(&mut conn, second, LEASE_TERM);
    terminate(&mut conn, &second, LEASE_TERM);
    let rec = expect_exit(&mut conn);
    assert_eq!(rec.job_id, second.job_id);
    ack(&mut conn, &rec);

    // The API's direct terminate still works, and its leader term is not kept either.
    assert_eq!(
        peer_terminate(addr, &terminate_request(&item, LEASE_TERM, u64::MAX)),
        TerminateStatus::Delivered
    );
    let rec = expect_exit(&mut conn);
    assert_eq!(rec.job_id, item.job_id);
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 42));
    ack(&mut conn, &rec);
    stack.wait_supervisor_gone(&item);

    // Nothing of it reached the journal: a restarted worker admits leader term 1 too.
    stack.crash_worker();
    drop(conn);
    stack.start_worker();
    let mut conn = stack.join(LEASE_TERM + 1, 30_000, 5_000);
    stack.spawn_ready(&mut conn, stack.item(12), LEASE_TERM + 1);
}

/// The API's direct `SnapshotRequest` reaches a worker from this host through `--listen`: the
/// worker looks the job up (a bare job is refused as having no snapshot), a wrong lease term
/// reads like an unknown job, and the request's leader term is not kept.
#[test]
fn inbound_loopback_snapshot_is_looked_up_and_cannot_raise_the_leader_term() {
    const LEASE_TERM: u64 = 3;

    let mut stack = Stack::new("rvisor-bare-inbound-snap");
    stack.start_worker();
    let mut conn = stack.join(LEASE_TERM, 30_000, 5_000);
    let addr = stack.listen_addr();
    let item = stack.item(14);
    let pid = stack.spawn_ready(&mut conn, item, LEASE_TERM);

    let snapshot = |job_id, lease_term| {
        let mut peer = TcpStream::connect(addr).expect("connect to worker --listen");
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let req = WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(u64::MAX),
            lease_term: LeaseTerm(lease_term),
            job_id,
            epoch: item.epoch,
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        });
        peer.write_all(&req.encode_frame(52).unwrap()).unwrap();
        match read_frame(&mut peer).expect("reply to an inbound SnapshotRequest") {
            (_, WorkerMessage::SnapshotResponse(resp)) => (resp.status, resp.message),
            (_, other) => panic!("expected SnapshotResponse, got {other:?}"),
        }
    };
    let (status, message) = snapshot(item.job_id, LEASE_TERM);
    assert_eq!(status, SnapshotStatus::Failed, "{message}");
    assert!(message.contains("bare"), "{message}");
    let unknown = snapshot(stack.item(15).job_id, LEASE_TERM);
    assert_eq!(unknown.0, SnapshotStatus::NotFound);
    assert_eq!(snapshot(item.job_id, LEASE_TERM - 1), unknown);
    assert!(alive(pid));

    // The control plane, still at leader term 1, is not stale.
    terminate(&mut conn, &item, LEASE_TERM);
    let rec = expect_exit(&mut conn);
    assert_eq!(rec.job_id, item.job_id);
    ack(&mut conn, &rec);
    stack.wait_supervisor_gone(&item);
}

/// A spec the supervisor cannot start is reported as a failed start with its reason, and
/// leaves no process, socket or job directory behind.
/// The source says where a job starts from and the runtime what runs it. An item where the two
/// disagree is refused as `InvalidSpec`, and one whose runtime this worker does not run as
/// `UnsupportedBuild`; neither starts anything, and the next item is admitted as usual.
#[test]
fn an_item_whose_runtime_and_source_disagree_or_is_not_run_here_is_refused() {
    let mut stack = Stack::new("rvisor-bare-runtime-byte");
    stack.start_worker();
    let mut conn = stack.join(1, 30_000, 5_000);

    let bare_as_rvisor = SpawnItem {
        runtime: JobRuntime::Rvisor,
        ..stack.item(30)
    };
    let cold_as_bare = SpawnItem {
        source: SpawnSource::ColdBoot { spec: stack.spec },
        ..stack.item(31)
    };
    let bare_as_vivid = SpawnItem {
        runtime: JobRuntime::Vivid,
        ..stack.item(32)
    };
    let vivid = SpawnItem {
        source: SpawnSource::ColdBoot { spec: stack.spec },
        runtime: JobRuntime::Vivid,
        ..stack.item(33)
    };
    for (item, reason) in [
        (bare_as_rvisor, RefusalReason::InvalidSpec),
        (cold_as_bare, RefusalReason::InvalidSpec),
        (bare_as_vivid, RefusalReason::InvalidSpec),
        (vivid, RefusalReason::UnsupportedBuild),
    ] {
        send(
            &mut conn,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![item],
            }),
            12,
        );
        let reply = expect(&mut conn, |m| {
            matches!(m, WorkerMessage::SpawnAdmitReply(_))
        });
        let WorkerMessage::SpawnAdmitReply(reply) = reply else {
            unreachable!()
        };
        assert_eq!(reply.job_id, item.job_id);
        assert_eq!(
            reply.decision,
            AdmitDecision::Refused(reason),
            "{:?} from {:?}",
            item.runtime,
            item.source
        );
        let (job_dir, _, warden_sock) = stack.paths(&item);
        assert!(!job_dir.exists() && !warden_sock.exists());
    }

    let pid = stack.spawn_ready(&mut conn, stack.item(34), 1);
    assert!(alive(pid));
}

#[test]
fn bare_specs_that_cannot_start_fail_with_a_reason_and_leave_nothing() {
    let mut stack = Stack::new("rvisor-bare-refuse");
    stack.start_worker();
    let mut conn = stack.join(1, 30_000, 5_000);

    let env = "PATH=/usr/bin:/bin";
    let missing_image = BlobId::new(stack.image.tag, [0x5A; 32]);
    let cases = [
        (
            stack.put_spec(stack.spec, LEADER, env),
            "must be a data blob",
        ),
        (stack.put_spec(missing_image, LEADER, env), "image blob"),
        (
            stack.put_spec(stack.image, LEADER, "NO_EQUALS_SIGN"),
            "KEY=VALUE",
        ),
        (
            stack
                .store
                .put_cold_boot_spec(&ColdBootSpec {
                    image: stack.image,
                    argv: vec!["sh".into(), "-c".into(), LEADER.into()],
                    env: vec![env.into()],
                    tty: true,
                    options: ColdBootOptions {
                        export_root: true,
                        ..Default::default()
                    },
                })
                .expect("put spec")
                .0,
            "cannot apply these spec settings: tty, export_root",
        ),
        (
            stack
                .store
                .put_cold_boot_spec(&ColdBootSpec {
                    image: stack.image,
                    argv: vec!["sh".into(), "-c".into(), LEADER.into()],
                    env: vec![env.into()],
                    tty: true,
                    options: Default::default(),
                })
                .expect("put spec")
                .0,
            "cannot apply these spec settings: tty",
        ),
        (
            stack
                .store
                .put_cold_boot_spec(&ColdBootSpec {
                    image: stack.image,
                    argv: vec!["sh".into(), "-c".into(), LEADER.into()],
                    env: vec![env.into()],
                    tty: false,
                    options: ColdBootOptions {
                        net_policy: Some(b"not-a-policy".to_vec()),
                        ..Default::default()
                    },
                })
                .expect("put spec")
                .0,
            "cannot apply these spec settings: net_policy",
        ),
    ];
    for (seq, (spec, reason)) in (20u64..).zip(cases) {
        let mut item = stack.item(seq);
        item.source = SpawnSource::Bare { spec };
        match spawn_admitted(&mut conn, item, 1) {
            ReadyOutcome::Failed { message, .. } => {
                assert!(message.contains(reason), "{reason}: {message}")
            }
            other => panic!("{reason}: expected a failed start, got {other:?}"),
        }
        stack.wait_supervisor_gone(&item);
        let (job_dir, exit_journal, _) = stack.paths(&item);
        assert!(!job_dir.exists(), "{reason}: job directory left behind");
        assert!(!exit_journal.exists(), "{reason}: exit journal left behind");
    }

    // The worker is unharmed and its capacity was given back.
    stack.spawn_ready(&mut conn, stack.item(30), 1);
}

/// The guard every test relies on: dropping the stack leaves no worker, supervisor, job or
/// helper, here with a 30 s lease that would otherwise keep them for that long.
#[test]
fn dropping_the_stack_leaves_no_process_behind() {
    let mut stack = Stack::new("rvisor-bare-guard");
    stack.start_worker();
    let mut conn = stack.join(1, 30_000, 5_000);
    let item = stack.item(13);
    let pid = stack.spawn_ready(&mut conn, item, 1);
    let helper = read_pid(&stack.paths(&item).0.join("helper"));
    let supervisor = parent_of(pid);
    let worker = stack.worker.as_ref().unwrap().id();
    assert_eq!(parent_of(supervisor), worker);

    drop(stack);
    for (what, pid) in [
        ("worker", worker),
        ("supervisor", supervisor),
        ("job", pid),
        ("helper", helper),
    ] {
        assert!(
            wait_dead(pid, Duration::from_secs(1)),
            "{what} outlived the test stack"
        );
    }
}
