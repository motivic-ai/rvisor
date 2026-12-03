#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! Real 3-node `rvisor-infra-data` Raft cluster supervised as `bare` jobs under a real
//! `rvisor-worker`, testing bounded `SIGTERM` leader rolling-restart and worker-crash survival.
//!
//! Skips when the sibling `rvisor-worker` binary is not built, unless
//! `RVISOR_REQUIRE_REAL_WORKER=1` (set in CI) turns the skip into a failure.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_infra_data::{CreateOrOpenReq, DataClient, DataError, LockMode, ObjectKind};
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobId, ExitReason, ExitRecord, FrameHeader, JobId, JobLimits,
    JobRuntime, JoinResponse, LeaderTerm, LeaseRenewResponse, LeaseTerm, PROTOCOL_VERSION,
    PlacementEpoch, ReadyOutcome, SpawnBatch, SpawnItem, SpawnMode, SpawnSource, TerminateRequest,
    TerminateStatus, WardenControlMessage, WardenTerminate, WorkerMessage,
};

const LEASE_MS: u64 = 60_000;
const FENCE_MARGIN_MS: u64 = 5_000;
const SHUTDOWN_TIMEOUT_MS: u64 = 1_500;
const TERMINATE_GRACE_MS: u32 = 4_000;
const ELECTION_TIMEOUT: Duration = Duration::from_secs(20);
const STOP_WAIT: Duration = Duration::from_secs(5);
const FRAME_WAIT: Duration = Duration::from_secs(15);

/// Locate `rvisor-worker` beside `rvisor-infra-data`, or skip unless `RVISOR_REQUIRE_REAL_WORKER`
/// is set.
fn worker_bin() -> Option<PathBuf> {
    let data_bin = Path::new(env!("CARGO_BIN_EXE_rvisor-infra-data"));
    let worker = data_bin.parent()?.join("rvisor-worker");
    if worker.is_file() {
        return Some(worker);
    }
    let msg = format!(
        "sibling rvisor-worker binary missing at {}; build it with \
         `cargo build --bin rvisor-worker --bin rvisor-infra-data`",
        worker.display()
    );
    assert!(
        std::env::var_os("RVISOR_REQUIRE_REAL_WORKER").is_none(),
        "{msg}"
    );
    eprintln!("skipping: {msg}");
    None
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-data-bare-raft-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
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

/// Tell the bare supervisor behind `sock` to kill its job (`Terminate(0)`) and wait until it exits.
fn stop_supervisor(sock: &Path) {
    let Ok(mut conn) = UnixStream::connect(sock) else {
        return;
    };
    let terminate = WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 });
    let _ = conn.write_all(&terminate.encode_frame(1).expect("encode terminate"));
    let _ = conn.set_read_timeout(Some(STOP_WAIT));
    let mut reply = [0u8; 256];
    while matches!(conn.read(&mut reply), Ok(n) if n > 0) {}
    drop(conn);
    if wait_until(STOP_WAIT, || (!sock.exists()).then_some(())).is_none() {
        eprintln!("bare supervisor at {} did not stop", sock.display());
    }
}

fn send_worker(conn: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    let frame = msg
        .encode_frame_with_version(PROTOCOL_VERSION, corr)
        .expect("encode worker frame");
    conn.write_all(&frame).expect("write worker frame");
}

fn read_worker_frame(conn: &mut TcpStream) -> Option<(FrameHeader, WorkerMessage)> {
    let mut hdr = [0u8; FrameHeader::WIRE_LEN];
    if let Err(e) = conn.read_exact(&mut hdr) {
        assert!(
            matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
            "read worker frame header: {e}"
        );
        return None;
    }
    let len = FrameHeader::decode(&hdr)
        .expect("decode worker frame header")
        .payload_len as usize;
    let mut frame = hdr.to_vec();
    frame.resize(FrameHeader::WIRE_LEN + len, 0);
    conn.read_exact(&mut frame[FrameHeader::WIRE_LEN..])
        .expect("read worker frame payload");
    Some(WorkerMessage::decode_frame(&frame).expect("decode worker frame"))
}

/// Read frames from the worker, automatically approving lease renewals so long-running tests
/// never fence on a slow runner, until one matches `pred`.
fn expect_worker(
    conn: &mut TcpStream,
    timeout: Duration,
    pred: impl Fn(&WorkerMessage) -> bool,
) -> WorkerMessage {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some((hdr, msg)) = read_worker_frame(conn) {
            if let WorkerMessage::LeaseRenewRequest(req) = &msg {
                send_worker(
                    conn,
                    &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                        worker_id: req.worker_id,
                        lease_term: req.current_lease_term,
                        lease_duration_ms: LEASE_MS,
                        fence_margin_ms: FENCE_MARGIN_MS,
                        accepted: true,
                    }),
                    hdr.correlation_id,
                );
            }
            if pred(&msg) {
                return msg;
            }
        }
    }
    panic!("expected worker frame did not arrive within {timeout:?}");
}

struct BareNode {
    id: u64,
    item: SpawnItem,
    client_addr: String,
    raft_addr: String,
    starts: u32,
}

/// Real `rvisor-worker` + mock control plane supervising a 3-node `rvisor-infra-data` Raft group.
struct BareRaftStack {
    worker_bin: PathBuf,
    worker: Option<Child>,
    cp: TcpListener,
    conn: Option<TcpStream>,
    store: LocalDirStore,
    data_image: BlobId,
    next_seq: u64,
    next_corr: u64,
    nodes: Vec<BareNode>,
    tmp: TempDir,
}

impl Drop for BareRaftStack {
    fn drop(&mut self) {
        // Stop every supervisor via its control socket first (which kills each job's process
        // group). This also covers supervisors that outlived a crashed worker.
        if let Ok(entries) = fs::read_dir(self.journal_dir()) {
            for sock in entries.flatten().map(|e| e.path()) {
                if sock.extension().is_some_and(|ext| ext == "sock") {
                    stop_supervisor(&sock);
                }
            }
        }
        // Kill the worker's process group (exact tracked PID) and reap the worker child.
        if let Some(mut worker) = self.worker.take() {
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{}", worker.id())])
                .stderr(Stdio::null())
                .status();
            let _ = worker.kill();
            let _ = worker.wait();
        }
    }
}

impl BareRaftStack {
    fn start(label: &str, worker_bin: PathBuf) -> Self {
        let tmp = TempDir::new(label);
        let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open blob dir");
        let data_bytes =
            fs::read(env!("CARGO_BIN_EXE_rvisor-infra-data")).expect("read rvisor-infra-data bin");
        let (data_image, _) = store.put_data(&data_bytes).expect("put data binary blob");
        let cp = TcpListener::bind("127.0.0.1:0").expect("bind mock control plane");

        let mut stack = Self {
            worker_bin,
            worker: None,
            cp,
            conn: None,
            store,
            data_image,
            next_seq: 1,
            next_corr: 10,
            nodes: Vec::new(),
            tmp,
        };
        stack.start_worker();
        stack.join_worker(1);
        stack.spawn_initial_cluster();
        stack
    }

    fn journal_dir(&self) -> PathBuf {
        self.tmp.path().join("journal")
    }

    fn state_dir(&self, node_id: u64) -> PathBuf {
        self.tmp.path().join(format!("state-{node_id}"))
    }

    fn addr_file(&self, node_id: u64, kind: &str, start: u32) -> PathBuf {
        self.tmp
            .path()
            .join(format!("node-{node_id}.{kind}-{start}"))
    }

    fn supervisor_sock(&self, item: &SpawnItem) -> PathBuf {
        let tag = format!(
            "{:x}-{:x}-{:x}-{:x}",
            item.job_id.shard, item.job_id.sequence, item.attempt.0, item.epoch.0
        );
        self.journal_dir().join(format!("s-{tag}.sock"))
    }

    fn next_corr(&mut self) -> u64 {
        let c = self.next_corr;
        self.next_corr += 1;
        c
    }

    fn start_worker(&mut self) {
        assert!(self.worker.is_none(), "worker already running");
        let child = Command::new(&self.worker_bin)
            .arg("--control-plane")
            .arg(self.cp.local_addr().unwrap().to_string())
            .args(["--listen", "127.0.0.1:0", "--blob-dir"])
            .arg(self.tmp.path().join("blobs"))
            .arg("--journal-dir")
            .arg(self.journal_dir())
            .arg("--warden-bin")
            .arg(self.tmp.path().join("no-warden"))
            .arg("--addr-file")
            .arg(self.tmp.path().join("worker.addr"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .process_group(0)
            .spawn()
            .expect("spawn rvisor-worker");
        self.worker = Some(child);
    }

    fn join_worker(&mut self, lease_term: u64) {
        self.cp.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut conn = loop {
            match self.cp.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("worker did not connect to mock control plane: {e}"),
            }
        };
        conn.set_nonblocking(false).unwrap();
        conn.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let (hdr, msg) = wait_until(Duration::from_secs(10), || read_worker_frame(&mut conn))
            .expect("worker JoinRequest");
        assert!(matches!(msg, WorkerMessage::JoinRequest(_)), "{msg:?}");
        send_worker(
            &mut conn,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 7,
                lease_term: LeaseTerm(lease_term),
                lease_duration_ms: LEASE_MS,
                fence_margin_ms: FENCE_MARGIN_MS,
                tunnel_key: [0x24; 32],
                telemetry_interval_ms: 500,
            }),
            hdr.correlation_id,
        );
        self.conn = Some(conn);
    }

    fn put_bare_spec(&self, argv: Vec<String>) -> BlobId {
        self.store
            .put_cold_boot_spec(&ColdBootSpec {
                image: self.data_image,
                argv,
                env: Vec::new(),
                tty: false,
                options: Default::default(),
            })
            .expect("put cold boot spec")
            .0
    }

    fn make_item(&mut self, spec: BlobId) -> SpawnItem {
        let seq = self.next_seq;
        self.next_seq += 1;
        let mut req_id = [0u8; 16];
        req_id[..8].copy_from_slice(&seq.to_le_bytes());
        SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: req_id,
            job_id: JobId::new(1, seq),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            source: SpawnSource::Bare { spec },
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

    fn spawn_bare(&mut self, spec: BlobId) -> SpawnItem {
        let item = self.make_item(spec);
        let corr = self.next_corr();
        let conn = self.conn.as_mut().expect("worker connected");
        send_worker(
            conn,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![item],
            }),
            corr,
        );
        match expect_worker(conn, FRAME_WAIT, |m| {
            matches!(m, WorkerMessage::SpawnAdmitReply(_))
        }) {
            WorkerMessage::SpawnAdmitReply(admit) => {
                assert_eq!(admit.decision, AdmitDecision::Admitted, "{admit:?}");
            }
            _ => unreachable!(),
        }
        let target_job = item.job_id;
        match expect_worker(
            conn,
            FRAME_WAIT,
            |m| matches!(m, WorkerMessage::SpawnReadyEvent(r) if r.job_id == target_job),
        ) {
            WorkerMessage::SpawnReadyEvent(ready) => {
                assert!(
                    matches!(ready.outcome, ReadyOutcome::Ready { .. }),
                    "bare job failed to start: {ready:?}"
                );
            }
            _ => unreachable!(),
        }
        item
    }

    fn spawn_initial_cluster(&mut self) {
        let ids = [1u64, 2, 3];
        let mut items = Vec::with_capacity(3);
        for &id in &ids {
            let mut argv = vec![
                "rvisor-infra-data".to_owned(),
                "--listen".to_owned(),
                "127.0.0.1:0".to_owned(),
                "--raft-listen".to_owned(),
                "127.0.0.1:0".to_owned(),
                "--node-id".to_owned(),
                id.to_string(),
                "--state-dir".to_owned(),
                self.state_dir(id).display().to_string(),
                "--addr-file".to_owned(),
                self.addr_file(id, "addr", 1).display().to_string(),
                "--raft-addr-file".to_owned(),
                self.addr_file(id, "raft", 1).display().to_string(),
                "--durability".to_owned(),
                "fdatasync".to_owned(),
                "--region".to_owned(),
                "us-east".to_owned(),
                "--shutdown-timeout-ms".to_owned(),
                SHUTDOWN_TIMEOUT_MS.to_string(),
            ];
            for &peer in ids.iter().filter(|&&p| p != id) {
                argv.push("--raft-peer".to_owned());
                argv.push(format!(
                    "{peer}=@{},@{}",
                    self.addr_file(peer, "raft", 1).display(),
                    self.addr_file(peer, "addr", 1).display(),
                ));
            }
            let spec = self.put_bare_spec(argv);
            items.push((id, self.spawn_bare(spec)));
        }

        for (id, item) in items {
            let client_addr = read_addr_file(&self.addr_file(id, "addr", 1), ELECTION_TIMEOUT);
            let raft_addr = read_addr_file(&self.addr_file(id, "raft", 1), ELECTION_TIMEOUT);
            self.nodes.push(BareNode {
                id,
                item,
                client_addr,
                raft_addr,
                starts: 1,
            });
        }
    }

    fn addrs(&self) -> Vec<String> {
        self.nodes.iter().map(|n| n.client_addr.clone()).collect()
    }

    /// Terminate node `idx` via `rvisor-worker` `TerminateRequest` with `grace_ms`, returning its
    /// `ExitRecord`, acking the exit, and waiting for its supervisor socket to disappear.
    fn terminate_node(&mut self, idx: usize, grace_ms: u32) -> ExitRecord {
        let item = self.nodes[idx].item;
        let sock = self.supervisor_sock(&item);
        let corr_term = self.next_corr();
        let corr_ack = self.next_corr();
        let conn = self.conn.as_mut().expect("worker connected");
        send_worker(
            conn,
            &WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                job_id: item.job_id,
                epoch: item.epoch,
                grace_ms,
            }),
            corr_term,
        );
        match expect_worker(conn, FRAME_WAIT, |m| {
            matches!(m, WorkerMessage::TerminateResponse(_))
        }) {
            WorkerMessage::TerminateResponse(resp) => {
                assert_eq!(resp.status, TerminateStatus::Delivered, "{resp:?}");
            }
            _ => unreachable!(),
        }
        let target_job = item.job_id;
        let rec = match expect_worker(
            conn,
            FRAME_WAIT,
            |m| matches!(m, WorkerMessage::ExitReport(r) if r.record.job_id == target_job),
        ) {
            WorkerMessage::ExitReport(report) => report.record,
            _ => unreachable!(),
        };
        send_worker(
            conn,
            &WorkerMessage::ExitAck {
                job_id: rec.job_id,
                attempt: rec.attempt,
                epoch: rec.epoch,
            },
            corr_ack,
        );
        assert!(
            wait_until(STOP_WAIT, || (!sock.exists()).then_some(())).is_some(),
            "supervisor socket {} did not disappear after exit",
            sock.display()
        );
        rec
    }

    /// Respawn node `idx` under `rvisor-worker` pointing at its original `--state-dir` and fixed
    /// peer addresses. Retries if a transient port conflict occurs on a shared host.
    fn respawn_node(&mut self, idx: usize) {
        let id = self.nodes[idx].id;
        let client_addr = self.nodes[idx].client_addr.clone();
        let raft_addr = self.nodes[idx].raft_addr.clone();
        let peers: Vec<(u64, String, String)> = self
            .nodes
            .iter()
            .filter(|n| n.id != id)
            .map(|n| (n.id, n.raft_addr.clone(), n.client_addr.clone()))
            .collect();

        for _ in 0..10 {
            let start = self.nodes[idx].starts + 1;
            self.nodes[idx].starts = start;
            let addr_file = self.addr_file(id, "addr", start);
            let raft_file = self.addr_file(id, "raft", start);
            let mut argv = vec![
                "rvisor-infra-data".to_owned(),
                "--listen".to_owned(),
                client_addr.clone(),
                "--raft-listen".to_owned(),
                raft_addr.clone(),
                "--node-id".to_owned(),
                id.to_string(),
                "--state-dir".to_owned(),
                self.state_dir(id).display().to_string(),
                "--addr-file".to_owned(),
                addr_file.display().to_string(),
                "--raft-addr-file".to_owned(),
                raft_file.display().to_string(),
                "--durability".to_owned(),
                "fdatasync".to_owned(),
                "--region".to_owned(),
                "us-east".to_owned(),
                "--shutdown-timeout-ms".to_owned(),
                SHUTDOWN_TIMEOUT_MS.to_string(),
            ];
            for (pid, praft, pclient) in &peers {
                argv.push("--raft-peer".to_owned());
                argv.push(format!("{pid}={praft},{pclient}"));
            }
            let spec = self.put_bare_spec(argv);
            let item = self.spawn_bare(spec);

            // Wait for the addr file to appear, or an early ExitReport if the port was busy.
            let deadline = Instant::now() + ELECTION_TIMEOUT;
            let mut started = false;
            while Instant::now() < deadline {
                if let Ok(s) = fs::read_to_string(&addr_file)
                    && !s.trim().is_empty()
                {
                    started = true;
                    break;
                }
                let sock = self.supervisor_sock(&item);
                if !sock.exists() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            if started {
                self.nodes[idx].item = item;
                return;
            }
            // Drain and ack the failed restart's exit report before retrying.
            let corr_ack = self.next_corr();
            let conn = self.conn.as_mut().expect("worker connected");
            let target_job = item.job_id;
            if let WorkerMessage::ExitReport(report) = expect_worker(
                conn,
                STOP_WAIT,
                |m| matches!(m, WorkerMessage::ExitReport(r) if r.record.job_id == target_job),
            ) {
                send_worker(
                    conn,
                    &WorkerMessage::ExitAck {
                        job_id: report.record.job_id,
                        attempt: report.record.attempt,
                        epoch: report.record.epoch,
                    },
                    corr_ack,
                );
            }
            thread::sleep(Duration::from_millis(100));
        }
        panic!("node {id} could not respawn on {client_addr} / {raft_addr}");
    }

    /// SIGKILL `rvisor-worker` alone (not its process group) and reap it, simulating a worker
    /// crash while bare supervisors and their jobs stay alive.
    fn crash_worker(&mut self) {
        let mut worker = self.worker.take().expect("worker running");
        let _ = worker.kill();
        let _ = worker.wait();
        self.conn = None;
    }
}

fn read_addr_file(path: &Path, timeout: Duration) -> String {
    wait_until(timeout, || {
        fs::read_to_string(path)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    })
    .unwrap_or_else(|| panic!("timed out waiting for addr file {}", path.display()))
}

/// Simple cluster client that follows `NotLeader` hints and rotates around unreachable or
/// draining nodes.
struct ClusterClient {
    addrs: Vec<String>,
    target: usize,
    conn: Option<DataClient>,
}

impl ClusterClient {
    fn new(addrs: Vec<String>) -> Self {
        Self {
            addrs,
            target: 0,
            conn: None,
        }
    }

    fn rotate(&mut self) {
        self.conn = None;
        self.target = (self.target + 1) % self.addrs.len();
    }

    /// Retry `op` across leader elections and `NotLeader` / `Draining` responses until it succeeds
    /// or `timeout` elapses, returning `(leader_idx, result)`.
    fn call<T>(
        &mut self,
        what: &str,
        timeout: Duration,
        mut op: impl FnMut(&mut DataClient) -> Result<T, DataError>,
    ) -> (usize, T) {
        let deadline = Instant::now() + timeout;
        loop {
            if self.conn.is_none() {
                match DataClient::connect_str(&self.addrs[self.target]) {
                    Ok(c) => {
                        let _ = c.set_timeouts(
                            Some(Duration::from_secs(5)),
                            Some(Duration::from_secs(5)),
                        );
                        self.conn = Some(c);
                    }
                    Err(e) => {
                        self.rotate();
                        assert!(Instant::now() < deadline, "{what}: {e}");
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                }
            }
            let last_err = match op(self.conn.as_mut().expect("connected")) {
                Ok(v) => return (self.target, v),
                Err(DataError::NotLeader { leader_addr, .. }) => {
                    if let Some(hint) = self.addrs.iter().position(|a| *a == leader_addr)
                        && hint != self.target
                    {
                        self.target = hint;
                        self.conn = None;
                    } else {
                        self.rotate();
                    }
                    format!("NotLeader({leader_addr})")
                }
                Err(e) => {
                    self.rotate();
                    e.to_string()
                }
            };
            assert!(Instant::now() < deadline, "{what} timed out: {last_err}");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn bare_supervised_3node_raft_leader_rolling_restart() {
    let Some(worker) = worker_bin() else {
        return;
    };
    let mut stack = BareRaftStack::start("rolling", worker);
    let addrs = stack.addrs();
    let mut cli = ClusterClient::new(addrs.clone());

    // 1. Wait for initial leader election and create Dict, Counter, Lock objects.
    let (_, dict) = cli.call("create dict", ELECTION_TIMEOUT, |c| {
        c.create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "app", "kv"))
    });
    let (_, ctr) = cli.call("create counter", ELECTION_TIMEOUT, |c| {
        c.create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "app", "hits"))
    });
    let (_, lock) = cli.call("create lock", ELECTION_TIMEOUT, |c| {
        c.create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "app", "mutex"))
    });

    // Write durable DictPut, CounterAdd, and LockAcquire (recording fencing token t1).
    cli.call("durable DictPut 1", ELECTION_TIMEOUT, |c| {
        c.dict_put(
            dict.object_id,
            &[(b"k1".as_slice(), b"v1".as_slice())],
            true,
        )
    });
    let (_, c1) = cli.call("durable CounterAdd 1", ELECTION_TIMEOUT, |c| {
        c.counter_add(ctr.object_id, 10, true)
    });
    assert_eq!(c1, 10);
    let (leader1, grant1) = cli.call("LockAcquire 1", ELECTION_TIMEOUT, |c| {
        c.lock_acquire(lock.object_id, "holder-1", LockMode::Exclusive, 30_000, 0)
    });
    let t1 = grant1.fencing_token;
    assert!(t1 >= 1, "expected positive fencing token, got {t1}");

    // 2. Open an idle DataClient connection directly to the current leader and verify it works.
    let mut idle_leader_conn =
        DataClient::connect_str(&addrs[leader1]).expect("connect idle client to leader");
    idle_leader_conn.ping(1).expect("ping leader");

    // Send TerminateRequest through rvisor-worker (grace 4000 ms > --shutdown-timeout-ms 1500).
    let rec1 = stack.terminate_node(leader1, TERMINATE_GRACE_MS);
    assert_eq!(
        (rec1.reason, rec1.exit_code),
        (ExitReason::Exited, 0),
        "leader should drain cleanly on SIGTERM before supervisor SIGKILL: {rec1:?}"
    );
    // The idle connection received the stream-0 Draining notice during graceful shutdown.
    assert!(
        matches!(
            idle_leader_conn.counter_add(ctr.object_id, 1, true),
            Err(DataError::Draining(_))
        ),
        "idle connection to terminated leader should observe Draining"
    );

    // 3. Remaining 2 bare-supervised replicas elect a new Raft leader, preserve all durable
    //    writes, accept new writes, and issue a strictly greater fencing token t2 > t1.
    let (leader2, got_k1) = cli.call("DictGet after leader1 stop", ELECTION_TIMEOUT, |c| {
        c.dict_get(dict.object_id, &[b"k1".as_slice()], false)
    });
    assert_ne!(leader2, leader1, "a different replica must lead now");
    assert_eq!(got_k1[0].as_ref().expect("k1 present").value, b"v1");

    let (_, got_c1) = cli.call("CounterGet after leader1 stop", ELECTION_TIMEOUT, |c| {
        c.counter_get(ctr.object_id, false)
    });
    assert_eq!(got_c1, 10);

    // Verify pre-failover lock is still held, release it, and acquire a fresh one with t2 > t1.
    cli.call("LockCheck holder-1 after failover", ELECTION_TIMEOUT, |c| {
        c.lock_check(lock.object_id, "holder-1", t1)
    });
    cli.call("LockRelease holder-1", ELECTION_TIMEOUT, |c| {
        c.lock_release(lock.object_id, "holder-1", t1)
    });
    let (_, grant2) = cli.call("LockAcquire holder-2", ELECTION_TIMEOUT, |c| {
        c.lock_acquire(lock.object_id, "holder-2", LockMode::Exclusive, 30_000, 0)
    });
    let t2 = grant2.fencing_token;
    assert!(t2 > t1, "expected fencing token t2 ({t2}) > t1 ({t1})");

    // Issue new durable writes while replica leader1 is down.
    cli.call("durable DictPut 2", ELECTION_TIMEOUT, |c| {
        c.dict_put(
            dict.object_id,
            &[(b"k2".as_slice(), b"v2".as_slice())],
            true,
        )
    });
    let (leader2, c2) = cli.call("durable CounterAdd 2", ELECTION_TIMEOUT, |c| {
        c.counter_add(ctr.object_id, 7, true)
    });
    assert_eq!(c2, 17);
    assert_ne!(leader2, leader1);

    // 4. Respawn the stopped replica (leader1) with the SAME --state-dir and peer addresses, and
    //    verify it rejoins and catches up to all writes performed while it was down.
    stack.respawn_node(leader1);
    assert!(
        wait_until(ELECTION_TIMEOUT, || {
            let mut c = DataClient::connect_str(&addrs[leader1]).ok()?;
            let v = c.counter_get(ctr.object_id, true).ok()?;
            (v >= 17).then_some(())
        })
        .is_some(),
        "rejoined replica {} did not catch up to counter >= 17",
        stack.nodes[leader1].id
    );

    // 5. Rolling-restart the SECOND replica (current leader2). With leader2 stopped, quorum
    //    (2 of 3) strictly requires the rejoined leader1 replica!
    let rec2 = stack.terminate_node(leader2, TERMINATE_GRACE_MS);
    assert_eq!(
        (rec2.reason, rec2.exit_code),
        (ExitReason::Exited, 0),
        "second leader should also drain cleanly on SIGTERM: {rec2:?}"
    );

    let (leader3, got_both) = cli.call("DictGet after leader2 stop", ELECTION_TIMEOUT, |c| {
        c.dict_get(dict.object_id, &[b"k1".as_slice(), b"k2".as_slice()], false)
    });
    assert_ne!(leader3, leader2);
    assert_eq!(got_both[0].as_ref().expect("k1").value, b"v1");
    assert_eq!(got_both[1].as_ref().expect("k2").value, b"v2");

    let (_, c3) = cli.call("durable CounterAdd 3", ELECTION_TIMEOUT, |c| {
        c.counter_add(ctr.object_id, 5, true)
    });
    assert_eq!(c3, 22);

    cli.call("LockRelease holder-2", ELECTION_TIMEOUT, |c| {
        c.lock_release(lock.object_id, "holder-2", t2)
    });
    let (_, grant3) = cli.call("LockAcquire holder-3", ELECTION_TIMEOUT, |c| {
        c.lock_acquire(lock.object_id, "holder-3", LockMode::Exclusive, 30_000, 0)
    });
    assert!(
        grant3.fencing_token > t2,
        "expected fencing token t3 ({}) > t2 ({t2})",
        grant3.fencing_token
    );
}

#[test]
fn bare_supervised_3node_raft_survives_worker_crash() {
    let Some(worker) = worker_bin() else {
        return;
    };
    let mut stack = BareRaftStack::start("worker-crash", worker);
    let addrs = stack.addrs();
    let socks: Vec<PathBuf> = stack
        .nodes
        .iter()
        .map(|n| stack.supervisor_sock(&n.item))
        .collect();
    let mut cli = ClusterClient::new(addrs.clone());

    // 1. Write durable DictPut + CounterAdd before crashing rvisor-worker.
    let (_, dict) = cli.call("create dict", ELECTION_TIMEOUT, |c| {
        c.create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "app", "kv"))
    });
    let (_, ctr) = cli.call("create counter", ELECTION_TIMEOUT, |c| {
        c.create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, "app", "hits"))
    });
    cli.call("pre-crash DictPut", ELECTION_TIMEOUT, |c| {
        c.dict_put(
            dict.object_id,
            &[(b"before".as_slice(), b"crash".as_slice())],
            true,
        )
    });
    let (_, c1) = cli.call("pre-crash CounterAdd", ELECTION_TIMEOUT, |c| {
        c.counter_add(ctr.object_id, 11, true)
    });
    assert_eq!(c1, 11);

    // 2. SIGKILL rvisor-worker alone; bare supervisors and their Raft replicas must keep running.
    stack.crash_worker();

    for (idx, (addr, sock)) in addrs.iter().zip(&socks).enumerate() {
        assert!(
            sock.exists(),
            "supervisor socket for node {} vanished on worker crash",
            idx + 1
        );
        let mut c = DataClient::connect_str(addr)
            .unwrap_or_else(|e| panic!("node {} unreachable after worker crash: {e}", idx + 1));
        c.ping(42)
            .unwrap_or_else(|e| panic!("node {} ping failed after worker crash: {e}", idx + 1));
    }

    // 3. Cluster continues serving linearizable reads and new durable writes.
    let (_, got) = cli.call("post-crash DictGet", ELECTION_TIMEOUT, |c| {
        c.dict_get(dict.object_id, &[b"before".as_slice()], false)
    });
    assert_eq!(got[0].as_ref().expect("before key").value, b"crash");

    cli.call("post-crash DictPut", ELECTION_TIMEOUT, |c| {
        c.dict_put(
            dict.object_id,
            &[(b"after".as_slice(), b"alive".as_slice())],
            true,
        )
    });
    let (_, c2) = cli.call("post-crash CounterAdd", ELECTION_TIMEOUT, |c| {
        c.counter_add(ctr.object_id, 9, true)
    });
    assert_eq!(c2, 20);
    let (_, got_after) = cli.call("post-crash DictGet after", ELECTION_TIMEOUT, |c| {
        c.dict_get(dict.object_id, &[b"after".as_slice()], false)
    });
    assert_eq!(got_after[0].as_ref().expect("after key").value, b"alive");

    // 4. Drop tears down every supervisor via its s-*.sock control socket, leaving no live
    //    replicas or sockets behind.
    drop(stack);
    for (idx, (addr, sock)) in addrs.iter().zip(&socks).enumerate() {
        assert!(
            !sock.exists(),
            "supervisor socket for node {} leaked after Drop",
            idx + 1
        );
        assert!(
            DataClient::connect_str(addr).is_err(),
            "node {} still listening at {addr} after Drop",
            idx + 1
        );
    }
}
