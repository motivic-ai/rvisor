#![forbid(unsafe_code)]

//! Black-box tests of the `bare` runtime: a real process supervised by a real `rvisor-worker`
//! against a mock control plane, with no warden.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobId, ExitReason, ExitRecord, FrameHeader, JobId, JobLimits,
    JoinResponse, LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch, ReadyOutcome,
    SpawnBatch, SpawnItem, SpawnMode, SpawnSource, TerminateRequest, TerminateStatus,
    WorkerMessage,
};
use rvisor_warden_control::ExitJournal;

/// Traps SIGTERM to exit 42, so an `Exited(42)` record proves SIGTERM reached the job. Leaves a
/// helper that ignores SIGTERM, which only the kill of the job's process group can stop.
const SCRIPT: &str = "(trap '' TERM; exec sleep 5) & echo $! > helper; echo $$ > pid; \
                      trap 'exit 42' TERM; while :; do sleep 0.02; done";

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

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Stack {
    tmp: TempDir,
    cp: TcpListener,
    spec: BlobId,
}

impl Stack {
    fn new(prefix: &str) -> Self {
        let tmp = TempDir::new(prefix);
        let store = LocalDirStore::open(tmp.0.join("blobs")).expect("open blob dir");
        let (image, _) = store
            .put_data(&fs::read("/bin/sh").expect("read /bin/sh"))
            .expect("put image");
        let (spec, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image,
                argv: vec!["sh".into(), "-c".into(), SCRIPT.into()],
                env: vec!["PATH=/usr/bin:/bin".into()],
            })
            .expect("put spec");
        let cp = TcpListener::bind("127.0.0.1:0").expect("bind mock control plane");
        Self { tmp, cp, spec }
    }

    fn journal_dir(&self) -> PathBuf {
        self.tmp.0.join("journal")
    }

    fn start_worker(&self) -> ChildGuard {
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
            .spawn()
            .expect("spawn worker");
        ChildGuard(child)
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
            request_id: [seq as u8; 16],
            job_id: JobId::new(1, seq),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            source: SpawnSource::Bare { spec: self.spec },
            mode: SpawnMode::Clone,
            limits: JobLimits {
                cpu_millis: 100,
                memory_mib: 64,
            },
            deadline_unix_ms: 4_000_000_000_000,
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
        let ready = expect(conn, |m| matches!(m, WorkerMessage::SpawnReadyEvent(_)));
        let WorkerMessage::SpawnReadyEvent(ready) = ready else {
            unreachable!()
        };
        assert!(
            matches!(ready.outcome, ReadyOutcome::Ready { .. }),
            "{:?}",
            ready.outcome
        );
        let pid = read_pid(&self.paths(&item).0.join("pid"));
        assert!(alive(pid));
        pid
    }
}

/// Wait for the job to write a pid into `path` (relative paths land in its job directory).
fn read_pid(path: &std::path::Path) -> u32 {
    wait_until(Duration::from_secs(5), || {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
    })
    .expect("job wrote a pid into its job directory")
}

fn send(conn: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    conn.write_all(&msg.encode_frame(corr).unwrap())
        .expect("write frame");
}

fn read_msg(conn: &mut TcpStream) -> Option<(u64, WorkerMessage)> {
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
    let (hdr, msg) = WorkerMessage::decode_frame(&frame).expect("decode frame");
    Some((hdr.correlation_id, msg))
}

/// Read frames, skipping telemetry and lease renewals, until one matches `pred`.
fn expect(conn: &mut TcpStream, pred: impl Fn(&WorkerMessage) -> bool) -> WorkerMessage {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some((_, msg)) = read_msg(conn)
            && pred(&msg)
        {
            return msg;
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

fn terminate(conn: &mut TcpStream, item: &SpawnItem, lease_term: u64, grace_ms: u32) {
    send(
        conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(lease_term),
            job_id: item.job_id,
            epoch: item.epoch,
            grace_ms,
        }),
        21,
    );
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
    let stack = Stack::new("rvisor-bare-term");
    let _worker = stack.start_worker();
    let mut conn = stack.join(1, 30_000, 5_000);
    let item = stack.item(1);
    let pid = stack.spawn_ready(&mut conn, item, 1);
    let (job_dir, _, _) = stack.paths(&item);
    assert!(job_dir.join(".rvisor-bare-exe").is_file());
    let helper = read_pid(&job_dir.join("helper"));
    assert!(alive(helper));

    terminate(&mut conn, &item, 1, 10_000);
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
    let stack = Stack::new("rvisor-bare-fence");
    let _worker = stack.start_worker();
    // The mock control plane never answers lease renewals.
    let mut conn = stack.join(1, 2_000, 500);
    let item = stack.item(2);
    let pid = stack.spawn_ready(&mut conn, item, 1);
    assert!(
        wait_dead(pid, Duration::from_secs(6)),
        "bare job still alive after the worker's lease expired"
    );
    stack.wait_supervisor_gone(&item);
}

#[test]
fn bare_job_dies_with_its_supervisor() {
    let stack = Stack::new("rvisor-bare-pdeathsig");
    let _worker = stack.start_worker();
    let mut conn = stack.join(1, 30_000, 5_000);
    let item = stack.item(5);
    let pid = stack.spawn_ready(&mut conn, item, 1);

    // The job's parent is the supervisor the worker started for it (not a process found by name).
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let ppid: i32 = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let supervisor = rustix::process::Pid::from_raw(ppid).unwrap();
    rustix::process::kill_process(supervisor, rustix::process::Signal::KILL).unwrap();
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
    let stack = Stack::new("rvisor-bare-orphan");
    let mut worker = stack.start_worker();
    let mut conn = stack.join(1, 2_000, 500);
    let item = stack.item(3);
    let pid = stack.spawn_ready(&mut conn, item, 1);

    let _ = worker.0.kill();
    let _ = worker.0.wait();
    assert!(
        alive(pid),
        "the job outlives a worker crash until the lease runs out"
    );
    assert!(
        wait_dead(pid, Duration::from_secs(6)),
        "bare job still alive after its lease expired with the worker gone"
    );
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
    let stack = Stack::new("rvisor-bare-reattach");
    let mut worker = stack.start_worker();
    let mut conn = stack.join(1, 30_000, 5_000);
    let item = stack.item(4);
    let pid = stack.spawn_ready(&mut conn, item, 1);

    let _ = worker.0.kill();
    let _ = worker.0.wait();
    drop(conn);
    let _worker = stack.start_worker();
    let mut conn = stack.join(2, 30_000, 5_000);
    assert!(alive(pid));

    terminate(&mut conn, &item, 2, 10_000);
    let rec = expect_exit(&mut conn);
    assert_eq!(rec.job_id, item.job_id);
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 42));
    ack(&mut conn, &rec);
    assert!(wait_dead(pid, Duration::from_secs(2)));
}

#[test]
fn inbound_listen_peer_cannot_spawn_cold_boot_or_bare_jobs() {
    let stack = Stack::new("rvisor-bare-inbound");
    let _worker = stack.start_worker();
    let mut conn = stack.join(1, 30_000, 5_000);
    let addr = wait_until(Duration::from_secs(5), || {
        fs::read_to_string(stack.tmp.0.join("worker.addr"))
            .ok()
            .and_then(|s| s.trim().parse::<std::net::SocketAddr>().ok())
    })
    .expect("worker wrote its --listen address");

    let bare = stack.item(6);
    let mut cold = stack.item(7);
    cold.source = SpawnSource::ColdBoot { spec: stack.spec };
    let mut peer = TcpStream::connect(addr).expect("connect to worker --listen");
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
