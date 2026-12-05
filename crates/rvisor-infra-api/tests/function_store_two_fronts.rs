#![forbid(unsafe_code)]

//! Black-box proof test: two `rvisor-infra-api` child processes sharing function pool state
//! through a three-node `rvisor-infra-data` Raft group and one `LogServer`.
//!
//! Scenarios verified:
//! 1. Define a function with revisions on A; B lists it within one poll interval.
//! 2. Scale through A; SIGKILL A; B serves the same replicas and scales down then up; zero untracked jobs.
//! 3. Restart A; A serves the definition and replicas as B left them.
//! 4. A and B scale the same revision concurrently for 20 rounds: after each round live jobs on
//!    the log equal the last desired count, no slot was used twice, and no job is untracked.
//! 5. Kill the data service leader while a patch is in flight (10 rounds): each patch either
//!    answers an error and is absent on both fronts after failover, or answers 200 and is present
//!    on both.
//! 6. Stop all three data nodes: public reads on both fronts still answer from cache (without
//!    exposing `X-Rvisor-Cache-Age-Ms`), internal `GET /internal/v1/functions` answers with
//!    `X-Rvisor-Cache-Age-Ms`, and patches answer `503` with `Retry-After`; restart the nodes:
//!    patch succeeds and nothing is lost.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_api::{FUNCTION_CACHE_AGE_HEADER, FUNCTION_STORE_DICT, FUNCTION_STORE_NAMESPACE};
use rvisor_infra_data::{CreateOrOpenReq, DataClient, ObjectKind};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{JobState, LogServer, ReadyReport, ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, FrameHeader, HostArch, JobId, JobKind, LeaderTerm, LeaseTerm,
    PlacementEpoch, PlacementRecord, RECORD_VERSION, RequestId, TerminateResponse, TerminateStatus,
    WorkerMessage,
};

const API_BIN: &str = env!("CARGO_BIN_EXE_rvisor-infra-api");
const ADMIN_KEY: &str = "two-fronts-admin-key";
const WORKER_ID: u64 = 42;
const SPEC_REV1: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const SPEC_REV2: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

fn temp_dir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-fn-two-fronts-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

struct ChildGuard {
    child: Child,
    exit: Option<ExitStatus>,
    stderr_path: PathBuf,
}

impl ChildGuard {
    fn spawn(mut cmd: Command, stderr_path: PathBuf) -> Self {
        let log = fs::File::create(&stderr_path).expect("create stderr file");
        let child = cmd
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("spawn child binary");
        Self {
            child,
            exit: None,
            stderr_path,
        }
    }

    fn try_exited(&mut self) -> Option<ExitStatus> {
        if self.exit.is_none() {
            self.exit = self.child.try_wait().expect("try_wait");
        }
        self.exit
    }

    fn kill_and_wait(&mut self) {
        if self.try_exited().is_none() {
            let _ = self.child.kill();
            self.exit = self.child.wait().ok();
        }
    }

    fn stderr_contents(&self) -> String {
        fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

fn data_binary_path() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let api_path = Path::new(API_BIN);
        let exe_dir = api_path.parent().expect("api bin parent dir");
        let exe_name = format!("rvisor-infra-data{}", std::env::consts::EXE_SUFFIX);
        let candidate = exe_dir.join(&exe_name);
        if candidate.is_file() {
            return candidate;
        }
        let target_dir = exe_dir.parent().expect("target dir");
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let status = Command::new(cargo)
            .arg("build")
            .arg("--manifest-path")
            .arg(workspace_root.join("Cargo.toml"))
            .arg("-p")
            .arg("rvisor-infra-data")
            .arg("--bin")
            .arg("rvisor-infra-data")
            .arg("--target-dir")
            .arg(target_dir)
            .status()
            .expect("build rvisor-infra-data binary");
        assert!(status.success(), "building rvisor-infra-data failed");
        assert!(
            candidate.is_file(),
            "expected rvisor-infra-data binary at {}",
            candidate.display()
        );
        candidate
    })
    .as_path()
}

fn wait_addr_file(path: &Path, timeout: Duration, procs: &mut [Option<ChildGuard>]) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(raw) = fs::read_to_string(path) {
            let trimmed = raw.trim();
            if let Ok(addr) = trimmed.parse::<SocketAddr>() {
                return addr;
            }
        }
        for slot in procs.iter_mut() {
            if let Some(p) = slot
                && let Some(status) = p.try_exited()
            {
                panic!(
                    "child exited prematurely ({status}) while waiting for {}:\n{}",
                    path.display(),
                    p.stderr_contents()
                );
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("timed out waiting for addr file {}", path.display());
}

struct DataRaftCluster {
    dir: PathBuf,
    procs: [Option<ChildGuard>; 3],
    client_addrs: [SocketAddr; 3],
    raft_addrs: [SocketAddr; 3],
}

impl DataRaftCluster {
    fn start(dir: &Path) -> Self {
        let bin = data_binary_path();
        let client_addr_files: Vec<PathBuf> = (1..=3)
            .map(|id| dir.join(format!("data-{id}.client.addr")))
            .collect();
        let raft_addr_files: Vec<PathBuf> = (1..=3)
            .map(|id| dir.join(format!("data-{id}.raft.addr")))
            .collect();

        let mut procs: [Option<ChildGuard>; 3] = [None, None, None];
        for idx in 0..3 {
            let id = (idx + 1) as u64;
            let state_dir = dir.join(format!("data-state-{id}"));
            let mut cmd = Command::new(bin);
            cmd.arg("--listen")
                .arg("127.0.0.1:0")
                .arg("--state-dir")
                .arg(&state_dir)
                .arg("--durability")
                .arg("buffered")
                .arg("--addr-file")
                .arg(&client_addr_files[idx])
                .arg("--node-id")
                .arg(id.to_string())
                .arg("--raft-listen")
                .arg("127.0.0.1:0")
                .arg("--raft-addr-file")
                .arg(&raft_addr_files[idx]);
            for peer_idx in 0..3 {
                if peer_idx == idx {
                    continue;
                }
                let pid = (peer_idx + 1) as u64;
                cmd.arg("--raft-peer").arg(format!(
                    "{pid}=@{},@{}",
                    raft_addr_files[peer_idx].display(),
                    client_addr_files[peer_idx].display()
                ));
            }
            procs[idx] = Some(ChildGuard::spawn(
                cmd,
                dir.join(format!("data-{id}.stderr")),
            ));
        }

        let mut client_addrs = [SocketAddr::from(([127, 0, 0, 1], 0)); 3];
        let mut raft_addrs = [SocketAddr::from(([127, 0, 0, 1], 0)); 3];
        for idx in 0..3 {
            raft_addrs[idx] =
                wait_addr_file(&raft_addr_files[idx], Duration::from_secs(20), &mut procs);
            client_addrs[idx] =
                wait_addr_file(&client_addr_files[idx], Duration::from_secs(20), &mut procs);
        }

        let cluster = Self {
            dir: dir.to_path_buf(),
            procs,
            client_addrs,
            raft_addrs,
        };
        let _ = cluster.wait_for_leader(Duration::from_secs(15));
        cluster
    }

    fn addrs_flag(&self) -> String {
        self.client_addrs
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }

    fn wait_for_leader(&self, timeout: Duration) -> (usize, u64) {
        let deadline = Instant::now() + timeout;
        let req = CreateOrOpenReq::named(
            ObjectKind::Dict,
            FUNCTION_STORE_NAMESPACE,
            FUNCTION_STORE_DICT,
        );
        while Instant::now() < deadline {
            for (idx, &addr) in self.client_addrs.iter().enumerate() {
                if self.procs[idx].is_none() {
                    continue;
                }
                let Ok(mut cli) = DataClient::connect_tcp(addr) else {
                    continue;
                };
                let _ = cli.set_timeouts(
                    Some(Duration::from_millis(500)),
                    Some(Duration::from_millis(500)),
                );
                if let Ok(resp) = cli.create_or_open(&req) {
                    return (idx, resp.object_id);
                }
            }
            thread::sleep(Duration::from_millis(25));
        }
        let mut logs = String::new();
        for (i, slot) in self.procs.iter().enumerate() {
            if let Some(p) = slot {
                logs.push_str(&format!(
                    "--- data-{} ---\n{}\n",
                    i + 1,
                    p.stderr_contents()
                ));
            }
        }
        panic!("timed out waiting for data Raft leader:\n{logs}");
    }

    fn read_raw_entry(&self, key: &str, timeout: Duration) -> Option<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let (leader_idx, object_id) = self.wait_for_leader(Duration::from_secs(5));
            let Ok(mut cli) = DataClient::connect_tcp(self.client_addrs[leader_idx]) else {
                thread::sleep(Duration::from_millis(20));
                continue;
            };
            let _ = cli.set_timeouts(
                Some(Duration::from_millis(500)),
                Some(Duration::from_millis(500)),
            );
            match cli.dict_get(object_id, &[key.as_bytes()], false) {
                Ok(mut items) => return items.pop().flatten().map(|it| it.value),
                Err(_) => thread::sleep(Duration::from_millis(25)),
            }
        }
        panic!("timed out reading key `{key}` from data service");
    }

    fn kill_node(&mut self, idx: usize) {
        if let Some(mut guard) = self.procs[idx].take() {
            guard.kill_and_wait();
        }
    }

    fn restart_node(&mut self, idx: usize) {
        self.kill_node(idx);
        let bin = data_binary_path();
        let id = (idx + 1) as u64;
        let state_dir = self.dir.join(format!("data-state-{id}"));
        let client_addr_file = self.dir.join(format!("data-{id}.restart.client.addr"));
        let raft_addr_file = self.dir.join(format!("data-{id}.restart.raft.addr"));

        for attempt in 0..60u32 {
            let _ = fs::remove_file(&client_addr_file);
            let _ = fs::remove_file(&raft_addr_file);
            let mut cmd = Command::new(bin);
            cmd.arg("--listen")
                .arg(self.client_addrs[idx].to_string())
                .arg("--state-dir")
                .arg(&state_dir)
                .arg("--durability")
                .arg("buffered")
                .arg("--addr-file")
                .arg(&client_addr_file)
                .arg("--node-id")
                .arg(id.to_string())
                .arg("--raft-listen")
                .arg(self.raft_addrs[idx].to_string())
                .arg("--raft-addr-file")
                .arg(&raft_addr_file);
            for peer_idx in 0..3 {
                if peer_idx == idx {
                    continue;
                }
                let pid = (peer_idx + 1) as u64;
                cmd.arg("--raft-peer").arg(format!(
                    "{pid}={},{}",
                    self.raft_addrs[peer_idx], self.client_addrs[peer_idx]
                ));
            }
            let stderr_path = self.dir.join(format!("data-{id}.restart-{attempt}.stderr"));
            let mut guard = ChildGuard::spawn(cmd, stderr_path);
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut bound = false;
            while Instant::now() < deadline {
                if client_addr_file.is_file() && raft_addr_file.is_file() {
                    bound = true;
                    break;
                }
                if guard.try_exited().is_some() {
                    break;
                }
                thread::sleep(Duration::from_millis(15));
            }
            if bound {
                self.procs[idx] = Some(guard);
                return;
            }
            let stderr = guard.stderr_contents();
            guard.kill_and_wait();
            if attempt == 59 || !stderr.contains("failed to bind") {
                panic!("failed to restart data node {id} after {attempt} retries:\n{stderr}");
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn stop_all(&mut self) {
        for idx in 0..3 {
            self.kill_node(idx);
        }
    }

    fn start_all(&mut self) {
        for idx in 0..3 {
            self.restart_node(idx);
        }
        let _ = self.wait_for_leader(Duration::from_secs(15));
    }
}

struct ApiFront {
    label: String,
    dir: PathBuf,
    log_addr: SocketAddr,
    data_addrs_flag: String,
    guard: Option<ChildGuard>,
    addr: SocketAddr,
    internal_addr: SocketAddr,
    generation: u32,
}

impl ApiFront {
    fn start(label: &str, dir: &Path, log_addr: SocketAddr, data_addrs_flag: String) -> Self {
        let mut front = Self {
            label: label.to_owned(),
            dir: dir.to_path_buf(),
            log_addr,
            data_addrs_flag,
            guard: None,
            addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            internal_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            generation: 0,
        };
        front.restart();
        front
    }

    fn kill_sigkill(&mut self) {
        if let Some(mut g) = self.guard.take() {
            g.kill_and_wait();
        }
    }

    fn restart(&mut self) {
        self.kill_sigkill();
        self.generation += 1;
        let addr_file = self
            .dir
            .join(format!("api-{}-{}.addr", self.label, self.generation));
        let internal_addr_file = self.dir.join(format!(
            "api-{}-{}.internal.addr",
            self.label, self.generation
        ));
        let stderr_path = self
            .dir
            .join(format!("api-{}-{}.stderr", self.label, self.generation));
        let _ = fs::remove_file(&addr_file);
        let _ = fs::remove_file(&internal_addr_file);

        let mut cmd = Command::new(API_BIN);
        cmd.arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--internal-listen")
            .arg("127.0.0.1:0")
            .arg("--log")
            .arg(self.log_addr.to_string())
            .arg("--data-addr")
            .arg(&self.data_addrs_flag)
            .arg("--api-key")
            .arg(ADMIN_KEY)
            .arg("--addr-file")
            .arg(&addr_file)
            .arg("--internal-addr-file")
            .arg(&internal_addr_file)
            .arg("--ready-timeout-ms")
            .arg("500");

        let mut procs = [Some(ChildGuard::spawn(cmd, stderr_path))];
        let addr = wait_addr_file(&addr_file, Duration::from_secs(15), &mut procs);
        let internal_addr =
            wait_addr_file(&internal_addr_file, Duration::from_secs(15), &mut procs);
        self.guard = procs[0].take();
        self.addr = addr;
        self.internal_addr = internal_addr;

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(resp) = http_request(self.addr, "GET", "/healthz", None, None)
                && resp.status == 200
            {
                return;
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!("timed out waiting for API front {} /healthz", self.label);
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn internal_addr(&self) -> SocketAddr {
        self.internal_addr
    }
}

struct HttpResp {
    status: u16,
    headers: BTreeMap<String, String>,
    body: String,
}

impl HttpResp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

fn find_u64_field(json: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\":");
    let start = json.find(&needle)? + needle.len();
    let rest = json[start..].trim_start();
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn count_revisions_in_body(json: &str) -> usize {
    let Some(start) = json.find("\"revisions\":[") else {
        return 0;
    };
    let slice = &json[start + "\"revisions\":[".len()..];
    let Some(end) = slice.find(']') else {
        return 0;
    };
    let inner = &slice[..end];
    inner.matches("\"revision\":").count()
}

fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
) -> std::io::Result<HttpResp> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let payload = body.unwrap_or("");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(tok) = bearer {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    if body.is_some() {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    req.push_str("\r\n");
    req.push_str(payload);
    stream.write_all(req.as_bytes())?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    let Some((head, resp_body)) = text.split_once("\r\n\r\n") else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("malformed HTTP response: {text:?}"),
        ));
    };
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("bad HTTP status line: {status_line:?}"),
            )
        })?;
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    Ok(HttpResp {
        status,
        headers,
        body: resp_body.to_owned(),
    })
}

fn api_call(addr: SocketAddr, method: &str, path: &str, body: Option<&str>) -> HttpResp {
    http_request(addr, method, path, Some(ADMIN_KEY), body)
        .unwrap_or_else(|e| panic!("HTTP {method} {path} to {addr} failed: {e}"))
}

fn scale_call(internal_addr: SocketAddr, name: &str, revision: u64, desired: u32) -> HttpResp {
    let body = format!(
        r#"{{"tenant_id":1,"name":"{name}","revision":{revision},"desired_replicas":{desired},"sample":{{"queued":1,"in_flight":0,"oldest_queued_age_ms":10,"sampled_at_unix_ms":1700000000100}}}}"#
    );
    api_call(
        internal_addr,
        "POST",
        "/internal/v1/functions/scale",
        Some(&body),
    )
}

fn try_scale_call(
    internal_addr: SocketAddr,
    name: &str,
    revision: u64,
    desired: u32,
) -> std::io::Result<HttpResp> {
    let body = format!(
        r#"{{"tenant_id":1,"name":"{name}","revision":{revision},"desired_replicas":{desired},"sample":{{"queued":1,"in_flight":0,"oldest_queued_age_ms":10,"sampled_at_unix_ms":1700000000100}}}}"#
    );
    http_request(
        internal_addr,
        "POST",
        "/internal/v1/functions/scale",
        Some(ADMIN_KEY),
        Some(&body),
    )
}

struct AutoMockWorker {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    term_handle: Option<JoinHandle<()>>,
    placer_handle: Option<JoinHandle<()>>,
}

impl AutoMockWorker {
    fn start(log: SharedShardLog) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock worker");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        log.register_worker(WorkerSummary {
            worker_id: WORKER_ID,
            identity: "two-fronts-worker".into(),
            spiffe_uri: String::new(),
            listen_addr: addr.to_string(),
            tunnel_addr: String::new(),
            arch: HostArch::X86_64,
            lease_term: LeaseTerm(1),
            total_cpu_millis: 64_000,
            free_cpu_millis: 64_000,
            total_memory_mib: 131_072,
            free_memory_mib: 131_072,
            reclaimable: false,
            draining: false,
            active_jobs: 0,
        });

        let stop = Arc::new(AtomicBool::new(false));
        let stop_term = Arc::clone(&stop);
        let log_term = log.clone();
        let term_handle = thread::spawn(move || {
            while !stop_term.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
                        if stream.read_exact(&mut hdr_buf).is_err() {
                            continue;
                        }
                        let Ok(hdr) = FrameHeader::decode(&hdr_buf) else {
                            continue;
                        };
                        let mut full =
                            Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
                        full.extend_from_slice(&hdr_buf);
                        let mut payload = vec![0u8; hdr.payload_len as usize];
                        if stream.read_exact(&mut payload).is_err() {
                            continue;
                        }
                        full.extend_from_slice(&payload);
                        let Ok((_, WorkerMessage::TerminateRequest(req))) =
                            WorkerMessage::decode_frame(&full)
                        else {
                            continue;
                        };
                        let _ = log_term.append_exit(
                            LeaderTerm(1),
                            ExitRecord {
                                record_version: RECORD_VERSION,
                                job_id: req.job_id,
                                reason: ExitReason::Exited,
                                worker_id: WORKER_ID,
                                epoch: PlacementEpoch(1),
                                attempt: Attempt(1),
                                exit_code: 0,
                                exited_at_unix_ms: 1_700_000_001_000,
                                cpu_usec_total: 0,
                                mem_byte_ms_total: 0,
                            },
                        );
                        let reply = WorkerMessage::TerminateResponse(TerminateResponse {
                            job_id: req.job_id,
                            status: TerminateStatus::AlreadyExited,
                        });
                        if let Ok(wire) = reply.encode_frame(hdr.correlation_id) {
                            let _ = stream.write_all(&wire);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let stop_placer = Arc::clone(&stop);
        let log_placer = log;
        let placer_handle = thread::spawn(move || {
            while !stop_placer.load(Ordering::Acquire) {
                for job in log_placer.list_jobs() {
                    if job.state == JobState::Pending
                        && log_placer
                            .append_placement(
                                LeaderTerm(1),
                                PlacementRecord::assigned(
                                    job.job_id,
                                    WORKER_ID,
                                    Attempt(1),
                                    PlacementEpoch(1),
                                    0,
                                    0,
                                    1_000,
                                ),
                            )
                            .is_ok()
                    {
                        log_placer.report_ready(ReadyReport {
                            job_id: job.job_id,
                            attempt: Attempt(1),
                            epoch: PlacementEpoch(1),
                            ready: true,
                            control_endpoint: format!(
                                "unix:///tmp/tf-{}-{}.sock",
                                job.job_id.shard, job.job_id.sequence
                            ),
                            error_code: 0,
                            error_message: String::new(),
                        });
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
        });

        Self {
            addr,
            stop,
            term_handle: Some(term_handle),
            placer_handle: Some(placer_handle),
        }
    }
}

impl Drop for AutoMockWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.term_handle.take() {
            let _ = h.join();
        }
        if let Some(h) = self.placer_handle.take() {
            let _ = h.join();
        }
    }
}

struct DecodedRevState {
    desired_replicas: u32,
    next_replica_slot: u64,
    replicas: Vec<JobId>,
    #[allow(dead_code)]
    pending_slots: Vec<u64>,
}

/// Minimal independent reader for the documented version-2 `RVFN` binary layout to verify
/// tracked replicas, desired count, and slot counter directly against the log.
fn decode_revisions_from_raw(raw: &[u8]) -> BTreeMap<u64, DecodedRevState> {
    let mut pos = 0usize;
    let take = |pos: &mut usize, n: usize| -> &[u8] {
        let s = &raw[*pos..*pos + n];
        *pos += n;
        s
    };
    let read_u8 = |pos: &mut usize| -> u8 { take(pos, 1)[0] };
    let read_u16 = |pos: &mut usize| -> u16 {
        let b = take(pos, 2);
        u16::from_le_bytes([b[0], b[1]])
    };
    let read_u32 = |pos: &mut usize| -> u32 {
        let b = take(pos, 4);
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    };
    let read_u64 = |pos: &mut usize| -> u64 {
        let b = take(pos, 8);
        u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    };
    let skip_opt_str = |pos: &mut usize| {
        if read_u8(pos) == 1 {
            let len = read_u32(pos) as usize;
            let _ = take(pos, len);
        }
    };

    assert_eq!(take(&mut pos, 4), b"RVFN");
    assert_eq!(read_u16(&mut pos), 4);
    let _gen = read_u64(&mut pos);
    let _seed = take(&mut pos, 16);
    let _highest_rev = read_u64(&mut pos);

    // current: FunctionPoolRecord
    let _tenant_id = read_u64(&mut pos);
    let name_len = read_u16(&mut pos) as usize;
    let _name = take(&mut pos, name_len);
    let _cur_rev = read_u64(&mut pos);
    skip_opt_str(&mut pos); // image
    skip_opt_str(&mut pos); // spec_digest
    let _queue_id = read_u64(&mut pos);
    let _shape = read_u32(&mut pos);
    let _cpu = read_u32(&mut pos);
    let _mem = read_u32(&mut pos);
    let _tier = read_u8(&mut pos);
    let _runtime = read_u8(&mut pos);
    let _tc = read_u32(&mut pos);
    let _mc = read_u32(&mut pos);
    let _min_r = read_u32(&mut pos);
    let _max_r = read_u32(&mut pos);
    let _buf_r = read_u32(&mut pos);
    let _su = read_u64(&mut pos);
    let _sd = read_u64(&mut pos);
    let _stale = read_u64(&mut pos);
    if read_u8(&mut pos) == 1 {
        let _qat = read_u64(&mut pos);
    }
    if read_u8(&mut pos) == 1 {
        let _mq = read_u64(&mut pos);
    }
    let _init_snapshot = read_u8(&mut pos);
    skip_opt_str(&mut pos); // init_snapshot_id
    skip_opt_str(&mut pos); // base_snapshot_id
    skip_opt_str(&mut pos); // service_id
    skip_opt_str(&mut pos); // default_variant
    let rule_count = read_u16(&mut pos);
    assert_eq!(rule_count, 0);
    let variant_count = read_u16(&mut pos);
    assert_eq!(variant_count, 0);
    let _created = read_u64(&mut pos);
    let _updated = read_u64(&mut pos);

    let rev_count = read_u16(&mut pos) as usize;
    let mut out = BTreeMap::new();
    for _ in 0..rev_count {
        let rev_num = read_u64(&mut pos);
        skip_opt_str(&mut pos);
        skip_opt_str(&mut pos);
        skip_opt_str(&mut pos); // init_snapshot_id
        let _q = read_u64(&mut pos);
        let _c = read_u64(&mut pos);
        let desired_replicas = read_u32(&mut pos);
        let next_replica_slot = read_u64(&mut pos);
        let _hold_until = read_u64(&mut pos);
        let rep_count = read_u32(&mut pos) as usize;
        let mut replicas = Vec::with_capacity(rep_count);
        for _ in 0..rep_count {
            let shard = read_u16(&mut pos);
            let sequence = read_u64(&mut pos);
            let _flags = read_u8(&mut pos);
            replicas.push(JobId { shard, sequence });
        }
        let pending_count = read_u32(&mut pos) as usize;
        let mut pending_slots = Vec::with_capacity(pending_count);
        for _ in 0..pending_count {
            pending_slots.push(read_u64(&mut pos));
        }
        out.insert(
            rev_num,
            DecodedRevState {
                desired_replicas,
                next_replica_slot,
                replicas,
                pending_slots,
            },
        );
    }
    assert_eq!(pos, raw.len(), "no trailing bytes in encoded entry");
    out
}

fn is_function_job(log: &SharedShardLog, job_id: JobId) -> bool {
    log.query_job(job_id)
        .create_request
        .is_some_and(|req| req.kind == JobKind::Function)
}

fn live_function_jobs_on_log(log: &SharedShardLog) -> BTreeSet<JobId> {
    log.list_jobs()
        .into_iter()
        .filter(|j| j.state != JobState::Exited && is_function_job(log, j.job_id))
        .map(|j| j.job_id)
        .collect()
}

fn wait_until<F>(deadline_dur: Duration, desc: &str, mut cond: F)
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + deadline_dur;
    while Instant::now() < deadline {
        if cond() {
            return;
        }
        thread::sleep(Duration::from_millis(30));
    }
    panic!("timed out waiting for: {desc}");
}

fn extract_rev_status(body: &str, rev: u64) -> Option<(u64, u64, u64, u64)> {
    let start = body.find("\"revisions\":[")? + "\"revisions\":[".len();
    let rest = &body[start..];
    let end = rest.find(']')?;
    let mut slice = &rest[..end];
    while let Some(open) = slice.find('{') {
        let after = &slice[open + 1..];
        let close = after.find('}')?;
        let obj = &after[..close];
        if find_u64_field(obj, "revision") == Some(rev) {
            let desired = find_u64_field(obj, "desired")?;
            let starting = find_u64_field(obj, "starting")?;
            let ready = find_u64_field(obj, "ready")?;
            let stopping = find_u64_field(obj, "stopping")?;
            return Some((desired, starting, ready, stopping));
        }
        slice = &after[close + 1..];
    }
    None
}

#[test]
fn two_api_fronts_share_durable_function_store_across_restarts_races_and_failover() {
    let tmp = temp_dir("main");

    // 1. Start LogServer + AutoMockWorker + 3-node rvisor-infra-data Raft group.
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut log_server = LogServer::bind("127.0.0.1:0", log.clone()).expect("bind LogServer");
    let log_addr = log_server.local_addr();
    let _worker = AutoMockWorker::start(log.clone());
    let mut data = DataRaftCluster::start(tmp.path());

    // Start two real rvisor-infra-api child processes pointed at the same log and data group.
    let mut front_a = ApiFront::start("a", tmp.path(), log_addr, data.addrs_flag());
    let front_b = ApiFront::start("b", tmp.path(), log_addr, data.addrs_flag());

    // -------------------------------------------------------------------------
    // Step 1: Define a function on A; B lists it with its revisions within one poll interval.
    // -------------------------------------------------------------------------
    let create_body =
        format!(r#"{{"name":"echo-fn","spec_digest":"{SPEC_REV1}","max_replicas":16}}"#);
    let r = api_call(front_a.addr(), "POST", "/v1/functions", Some(&create_body));
    assert_eq!(r.status, 201, "create failed: {}", r.body);

    let patch_v2 = format!(r#"{{"spec_digest":"{SPEC_REV2}"}}"#);
    let r = api_call(
        front_a.addr(),
        "PATCH",
        "/v1/functions/echo-fn",
        Some(&patch_v2),
    );
    assert_eq!(r.status, 200, "patch v2 failed: {}", r.body);

    wait_until(
        Duration::from_secs(5),
        "front B lists echo-fn with revisions 1 and 2",
        || {
            let resp = api_call(front_b.addr(), "GET", "/v1/functions", None);
            resp.status == 200
                && resp.body.contains("\"name\":\"echo-fn\"")
                && find_u64_field(&resp.body, "revision") == Some(2)
                && count_revisions_in_body(&resp.body) == 2
        },
    );

    // -------------------------------------------------------------------------
    // Step 2: Scale through A; SIGKILL A; B sees same replicas, scales down then up;
    // zero untracked replica jobs.
    // -------------------------------------------------------------------------
    let r = scale_call(front_a.internal_addr(), "echo-fn", 2, 3);
    assert_eq!(r.status, 200, "scale to 3 on A failed: {}", r.body);
    let initial_live = live_function_jobs_on_log(&log);
    assert_eq!(initial_live.len(), 3, "expected 3 live jobs after scale");

    // Wait for AutoMockWorker to place all 3 so scale-down can terminate cleanly.
    wait_until(Duration::from_secs(5), "all 3 replicas placed", || {
        initial_live
            .iter()
            .all(|&id| log.query_job(id).state == JobState::Running)
    });

    front_a.kill_sigkill();

    wait_until(
        Duration::from_secs(5),
        "front B status shows 3 replicas after SIGKILL of A",
        || {
            let resp = api_call(front_b.addr(), "GET", "/v1/functions/echo-fn/status", None);
            if resp.status != 200 {
                return false;
            }
            matches!(
                extract_rev_status(&resp.body, 2),
                Some((3, starting, ready, 0)) if starting + ready == 3
            )
        },
    );

    // Scale down to 1 on B.
    let r = scale_call(front_b.internal_addr(), "echo-fn", 2, 1);
    assert_eq!(r.status, 200, "scale down to 1 on B failed: {}", r.body);
    let after_down = live_function_jobs_on_log(&log);
    assert_eq!(after_down.len(), 1);
    assert!(after_down.is_subset(&initial_live));
    let raw = data
        .read_raw_entry("1/echo-fn", Duration::from_secs(5))
        .expect("entry present");
    let decoded = decode_revisions_from_raw(&raw);
    let tracked_down: BTreeSet<JobId> = decoded[&2].replicas.iter().copied().collect();
    assert_eq!(
        tracked_down, after_down,
        "no untracked job after scale down"
    );

    // Scale up to 4 on B.
    let r = scale_call(front_b.internal_addr(), "echo-fn", 2, 4);
    assert_eq!(r.status, 200, "scale up to 4 on B failed: {}", r.body);
    let after_up = live_function_jobs_on_log(&log);
    assert_eq!(after_up.len(), 4);
    assert!(after_down.is_subset(&after_up));
    let raw = data
        .read_raw_entry("1/echo-fn", Duration::from_secs(5))
        .expect("entry present");
    let decoded = decode_revisions_from_raw(&raw);
    let tracked_up: BTreeSet<JobId> = decoded[&2].replicas.iter().copied().collect();
    assert_eq!(tracked_up, after_up, "no untracked job after scale up");

    // Extend Step 2: kill A mid-flight while scaling up for 5 rounds with short random delays,
    // asserting on B after each round that live replica jobs equal tracked replicas within a deadline.
    let mut prng_state = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0x9e37_79b9_7f4a_7c15u64, |d| d.as_nanos() as u64)
        | 1;
    for kill_round in 0..5u32 {
        front_a.restart();
        wait_until(
            Duration::from_secs(5),
            "live jobs placed before in-flight kill round",
            || {
                live_function_jobs_on_log(&log)
                    .iter()
                    .all(|&id| log.query_job(id).state == JobState::Running)
            },
        );
        let r = scale_call(front_b.internal_addr(), "echo-fn", 2, 1);
        assert_eq!(
            r.status, 200,
            "kill round {kill_round}: scale down to 1 on B failed: {}",
            r.body
        );
        wait_until(
            Duration::from_secs(5),
            "single baseline replica placed",
            || {
                let live = live_function_jobs_on_log(&log);
                live.len() == 1
                    && live
                        .iter()
                        .all(|&id| log.query_job(id).state == JobState::Running)
            },
        );

        let target_up = 5 + (kill_round % 3); // 5, 6, 7, 5, 6 (within max_replicas=8)
        let internal_addr_a = front_a.internal_addr();
        let scale_thread = thread::spawn(move || {
            let _ = try_scale_call(internal_addr_a, "echo-fn", 2, target_up);
        });

        // Short pseudo-random delay (1..=15 ms) so SIGKILL lands across steps (a)/(b)/(c).
        prng_state ^= prng_state << 13;
        prng_state ^= prng_state >> 7;
        prng_state ^= prng_state << 17;
        let delay_ms = 1 + (prng_state % 15);
        thread::sleep(Duration::from_millis(delay_ms));

        front_a.kill_sigkill();
        let _ = scale_thread.join();

        wait_until(
            Duration::from_secs(8),
            &format!("kill round {kill_round}: B converges live jobs == tracked replicas"),
            || {
                let st_resp = api_call(front_b.addr(), "GET", "/v1/functions/echo-fn/status", None);
                if st_resp.status != 200 {
                    return false;
                }
                let Some(raw) = data.read_raw_entry("1/echo-fn", Duration::from_secs(2)) else {
                    return false;
                };
                let dec = decode_revisions_from_raw(&raw);
                let Some(rev2) = dec.get(&2) else {
                    return false;
                };
                if !rev2.pending_slots.is_empty() {
                    return false;
                }
                let tracked: BTreeSet<JobId> = rev2.replicas.iter().copied().collect();
                let live = live_function_jobs_on_log(&log);
                if tracked != live {
                    return false;
                }
                matches!(
                    extract_rev_status(&st_resp.body, 2),
                    Some((_, starting, ready, 0)) if (starting + ready) as usize == tracked.len()
                )
            },
        );
    }

    // Leave rev 2 at 4 placed replicas on B before Step 3 restarts A.
    wait_until(
        Duration::from_secs(5),
        "live jobs placed before restoring 4 replicas",
        || {
            live_function_jobs_on_log(&log)
                .iter()
                .all(|&id| log.query_job(id).state == JobState::Running)
        },
    );
    let r = scale_call(front_b.internal_addr(), "echo-fn", 2, 4);
    assert_eq!(r.status, 200, "restore 4 replicas on B failed: {}", r.body);

    // -------------------------------------------------------------------------
    // Step 3: Restart A; it serves the definition and replicas as B left them.
    // -------------------------------------------------------------------------
    front_a.restart();
    let get_a = api_call(front_a.addr(), "GET", "/v1/functions/echo-fn", None);
    assert_eq!(get_a.status, 200, "restarted A GET failed: {}", get_a.body);
    assert_eq!(find_u64_field(&get_a.body, "revision"), Some(2));
    let status_a = api_call(front_a.addr(), "GET", "/v1/functions/echo-fn/status", None);
    assert_eq!(
        status_a.status, 200,
        "restarted A status failed: {}",
        status_a.body
    );
    let st = extract_rev_status(&status_a.body, 2).expect("rev 2 in restarted A status");
    assert_eq!(st.0, 4, "restarted A desired count mismatch: {st:?}");
    assert_eq!(
        st.1 + st.2,
        4,
        "restarted A live replica count mismatch: {st:?}"
    );
    assert_eq!(st.3, 0, "restarted A stopping count mismatch: {st:?}");

    // -------------------------------------------------------------------------
    // Step 4: A and B scale the same revision concurrently for 20 rounds.
    // -------------------------------------------------------------------------
    let rounds: [(u32, u32); 20] = [
        (2, 5),
        (6, 1),
        (3, 3),
        (0, 4),
        (5, 2),
        (1, 7),
        (4, 0),
        (2, 6),
        (5, 5),
        (3, 1),
        (0, 0),
        (4, 2),
        (6, 3),
        (1, 5),
        (2, 0),
        (7, 4),
        (3, 6),
        (5, 1),
        (2, 4),
        (3, 2),
    ];

    for (round_idx, &(count_a, count_b)) in rounds.iter().enumerate() {
        // Ensure all currently live jobs are placed before racing scales so terminates succeed.
        wait_until(
            Duration::from_secs(5),
            "live jobs placed before round",
            || {
                live_function_jobs_on_log(&log)
                    .iter()
                    .all(|&id| log.query_job(id).state == JobState::Running)
            },
        );

        let internal_addr_a = front_a.internal_addr();
        let internal_addr_b = front_b.internal_addr();
        let barrier = Arc::new(Barrier::new(2));
        let b1 = Arc::clone(&barrier);
        let t_a = thread::spawn(move || {
            b1.wait();
            scale_call(internal_addr_a, "echo-fn", 2, count_a)
        });
        let b2 = Arc::clone(&barrier);
        let t_b = thread::spawn(move || {
            b2.wait();
            scale_call(internal_addr_b, "echo-fn", 2, count_b)
        });

        let resp_a = t_a.join().expect("thread A panicked");
        let resp_b = t_b.join().expect("thread B panicked");
        assert_eq!(
            resp_a.status, 200,
            "round {round_idx}: A scale({count_a}) failed: {}",
            resp_a.body
        );
        assert_eq!(
            resp_b.status, 200,
            "round {round_idx}: B scale({count_b}) failed: {}",
            resp_b.body
        );

        let raw = data
            .read_raw_entry("1/echo-fn", Duration::from_secs(5))
            .expect("entry present");
        let decoded = decode_revisions_from_raw(&raw);
        let rev2 = &decoded[&2];
        let tracked_set: BTreeSet<JobId> = rev2.replicas.iter().copied().collect();
        let live_set = live_function_jobs_on_log(&log);

        assert_eq!(
            tracked_set.len(),
            rev2.replicas.len(),
            "round {round_idx}: duplicate tracked JobId in entry"
        );
        assert_eq!(
            live_set, tracked_set,
            "round {round_idx}: live jobs on log must equal tracked replicas (no untracked jobs)"
        );
        assert!(
            rev2.desired_replicas == count_a || rev2.desired_replicas == count_b,
            "round {round_idx}: last desired {} must be one of ({count_a}, {count_b})",
            rev2.desired_replicas
        );
        assert_eq!(
            live_set.len(),
            rev2.desired_replicas as usize,
            "round {round_idx}: live job count must equal last desired count {}",
            rev2.desired_replicas
        );

        // Verify no slot was ever used twice: every JobId created on the log has a unique
        // request_id and the total distinct JobIds created equals next_replica_slot.
        let all_fn_jobs: Vec<_> = log
            .list_jobs()
            .into_iter()
            .filter(|j| is_function_job(&log, j.job_id))
            .collect();
        let mut req_ids: BTreeSet<RequestId> = BTreeSet::new();
        for j in &all_fn_jobs {
            let req = log.query_job(j.job_id).create_request.unwrap();
            assert!(
                req_ids.insert(req.request_id),
                "round {round_idx}: duplicate request_id across distinct jobs"
            );
        }
        assert_eq!(
            all_fn_jobs.len() as u64,
            rev2.next_replica_slot,
            "round {round_idx}: total distinct jobs created ({}) != next_replica_slot ({})",
            all_fn_jobs.len(),
            rev2.next_replica_slot
        );
    }

    // -------------------------------------------------------------------------
    // Step 5: Kill data service leader while a patch is in flight (10 rounds).
    // -------------------------------------------------------------------------
    let probe_body = format!(r#"{{"name":"probe-fn","spec_digest":"{SPEC_REV1}"}}"#);
    let r = api_call(front_a.addr(), "POST", "/v1/functions", Some(&probe_body));
    assert_eq!(r.status, 201, "create probe-fn failed: {}", r.body);

    let mut expected_buf: u64 = find_u64_field(
        &api_call(front_a.addr(), "GET", "/v1/functions/echo-fn", None).body,
        "buffer_replicas",
    )
    .expect("initial buffer_replicas");

    for round in 0..10u64 {
        let (leader_idx, _) = data.wait_for_leader(Duration::from_secs(15));
        let target_buf = 100 + round;
        let target_addr = if round % 2 == 0 {
            front_a.addr()
        } else {
            front_b.addr()
        };
        let patch_body = format!(r#"{{"buffer_replicas":{target_buf}}}"#);
        let barrier = Arc::new(Barrier::new(2));
        let b_patch = Arc::clone(&barrier);
        let patch_thread = thread::spawn(move || {
            b_patch.wait();
            api_call(
                target_addr,
                "PATCH",
                "/v1/functions/echo-fn",
                Some(&patch_body),
            )
        });

        // Release patch and SIGKILL the leader immediately (small round-varying jitter so
        // different rounds hit before, during, and after Raft replication).
        barrier.wait();
        let jitter_ms = (round % 4) * 2;
        if jitter_ms > 0 {
            thread::sleep(Duration::from_millis(jitter_ms));
        }
        data.kill_node(leader_idx);

        let patch_resp = patch_thread.join().expect("patch thread panicked");

        // Wait for the surviving 2 nodes to elect a new leader.
        let _ = data.wait_for_leader(Duration::from_secs(15));

        // Prove BOTH fronts completed a fresh full-dict poll from the new leader without using
        // fixed sleeps: write probe-fn through B and wait for A to observe it (only possible via
        // A's background load_all), then write probe-fn through A and wait for B to observe it.
        let probe_for_a = 200 + round * 2;
        let probe_patch_b = format!(r#"{{"buffer_replicas":{probe_for_a}}}"#);
        wait_until(
            Duration::from_secs(10),
            "post-failover probe patch on B succeeds",
            || {
                api_call(
                    front_b.addr(),
                    "PATCH",
                    "/v1/functions/probe-fn",
                    Some(&probe_patch_b),
                )
                .status
                    == 200
            },
        );
        wait_until(
            Duration::from_secs(10),
            &format!("front A polled probe-fn after failover round {round}"),
            || {
                let r = api_call(front_a.addr(), "GET", "/v1/functions/probe-fn", None);
                r.status == 200
                    && r.header(FUNCTION_CACHE_AGE_HEADER).is_none()
                    && find_u64_field(&r.body, "buffer_replicas") == Some(probe_for_a)
            },
        );

        let probe_for_b = probe_for_a + 1;
        let probe_patch_a = format!(r#"{{"buffer_replicas":{probe_for_b}}}"#);
        wait_until(
            Duration::from_secs(10),
            "post-failover probe patch on A succeeds",
            || {
                api_call(
                    front_a.addr(),
                    "PATCH",
                    "/v1/functions/probe-fn",
                    Some(&probe_patch_a),
                )
                .status
                    == 200
            },
        );
        wait_until(
            Duration::from_secs(10),
            &format!("front B polled probe-fn after failover round {round}"),
            || {
                let r = api_call(front_b.addr(), "GET", "/v1/functions/probe-fn", None);
                r.status == 200
                    && r.header(FUNCTION_CACHE_AGE_HEADER).is_none()
                    && find_u64_field(&r.body, "buffer_replicas") == Some(probe_for_b)
            },
        );

        let got_a = find_u64_field(
            &api_call(front_a.addr(), "GET", "/v1/functions/echo-fn", None).body,
            "buffer_replicas",
        )
        .expect("front A buffer_replicas");
        let got_b = find_u64_field(
            &api_call(front_b.addr(), "GET", "/v1/functions/echo-fn", None).body,
            "buffer_replicas",
        )
        .expect("front B buffer_replicas");

        if patch_resp.status == 200 {
            assert_eq!(
                got_a, target_buf,
                "round {round}: patch answered 200 but front A has {got_a} != {target_buf}"
            );
            assert_eq!(
                got_b, target_buf,
                "round {round}: patch answered 200 but front B has {got_b} != {target_buf}"
            );
            expected_buf = target_buf;
        } else {
            assert_eq!(
                patch_resp.status, 503,
                "round {round}: unexpected non-200 patch status {}: {}",
                patch_resp.status, patch_resp.body
            );
            assert_eq!(
                got_a, expected_buf,
                "round {round}: patch answered 503 but front A has {got_a} != {expected_buf}"
            );
            assert_eq!(
                got_b, expected_buf,
                "round {round}: patch answered 503 but front B has {got_b} != {expected_buf}"
            );
        }

        // Bring the killed data node back before the next round.
        data.restart_node(leader_idx);
    }

    // -------------------------------------------------------------------------
    // Step 6: Stop all three data nodes: public reads answer from cache without
    // exposing cache-age header, internal discovery answers with cache-age
    // header; patches answer 503 + Retry-After; restart nodes: patch succeeds and
    // nothing was lost.
    // -------------------------------------------------------------------------
    let live_before_outage = live_function_jobs_on_log(&log);
    data.stop_all();

    let patch_down = r#"{"buffer_replicas":777}"#;
    for (label, addr, internal_addr) in [
        ("A", front_a.addr(), front_a.internal_addr()),
        ("B", front_b.addr(), front_b.internal_addr()),
    ] {
        let p = api_call(addr, "PATCH", "/v1/functions/echo-fn", Some(patch_down));
        assert_eq!(
            p.status, 503,
            "front {label} PATCH while data down must be 503: {}",
            p.body
        );
        assert!(
            p.header("retry-after").is_some(),
            "front {label} 503 must include Retry-After header"
        );

        let get_r = api_call(addr, "GET", "/v1/functions/echo-fn", None);
        assert_eq!(get_r.status, 200, "front {label} cached GET failed");
        assert!(
            get_r.header(FUNCTION_CACHE_AGE_HEADER).is_none(),
            "front {label} public GET must omit cache-age header"
        );
        assert_eq!(
            find_u64_field(&get_r.body, "buffer_replicas"),
            Some(expected_buf)
        );

        let list_r = api_call(addr, "GET", "/v1/functions", None);
        assert_eq!(list_r.status, 200);
        assert!(
            list_r.header(FUNCTION_CACHE_AGE_HEADER).is_none(),
            "front {label} public list must omit cache-age header"
        );

        let status_r = api_call(addr, "GET", "/v1/functions/echo-fn/status", None);
        assert_eq!(status_r.status, 200);
        assert!(
            status_r.header(FUNCTION_CACHE_AGE_HEADER).is_none(),
            "front {label} public status must omit cache-age header"
        );

        let internal_r = api_call(internal_addr, "GET", "/internal/v1/functions", None);
        assert_eq!(
            internal_r.status, 200,
            "front {label} cached internal list failed"
        );
        let age_hdr = internal_r
            .header(FUNCTION_CACHE_AGE_HEADER)
            .unwrap_or_else(|| {
                panic!("front {label} cached internal list missing cache-age header")
            });
        assert!(
            age_hdr.parse::<u64>().is_ok(),
            "invalid cache-age header value: {age_hdr:?}"
        );
    }

    // Restart all three data nodes and verify recovery and durability.
    data.start_all();

    let p = api_call(
        front_a.addr(),
        "PATCH",
        "/v1/functions/echo-fn",
        Some(patch_down),
    );
    assert_eq!(
        p.status, 200,
        "PATCH after data cluster restart failed: {}",
        p.body
    );

    for (label, addr, internal_addr) in [
        ("A", front_a.addr(), front_a.internal_addr()),
        ("B", front_b.addr(), front_b.internal_addr()),
    ] {
        wait_until(
            Duration::from_secs(10),
            &format!("front {label} observes recovered patch 777 without cache-age header"),
            || {
                let r = api_call(addr, "GET", "/v1/functions/echo-fn", None);
                let ir = api_call(internal_addr, "GET", "/internal/v1/functions", None);
                r.status == 200
                    && ir.status == 200
                    && ir.header(FUNCTION_CACHE_AGE_HEADER).is_none()
                    && find_u64_field(&r.body, "buffer_replicas") == Some(777)
                    && find_u64_field(&r.body, "revision") == Some(2)
                    && count_revisions_in_body(&r.body) == 2
            },
        );
    }

    let raw_after = data
        .read_raw_entry("1/echo-fn", Duration::from_secs(5))
        .expect("echo-fn still present after full cluster restart");
    let decoded_after = decode_revisions_from_raw(&raw_after);
    let tracked_after: BTreeSet<JobId> = decoded_after[&2].replicas.iter().copied().collect();
    assert_eq!(
        tracked_after, live_before_outage,
        "tracked replicas must survive full data cluster restart intact"
    );

    log_server.shutdown();
}
