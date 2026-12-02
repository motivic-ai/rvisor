#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_infra_api::{ApiBackend, ApiConfig, ApiServer};
use rvisor_infra_log::rpc::{ControlMessage, read_control_frame, write_control_frame};
use rvisor_infra_log::{LogServer, ReadyReport, ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, CreateMode, Digest, ExitReason, ExitRecord, HashAlgorithm,
    JobId, LeaderTerm, PlacementEpoch, PlacementKind, PlacementRecord, RECORD_VERSION,
};

type HookFn = Box<dyn FnOnce() + Send>;

/// Minimal `"RVSC"` proxy sitting between `ApiServer` and `LogServer`.
/// When an armed hook is present, it fires right BEFORE forwarding an incoming
/// `ControlMessage::AppendCreate` with `CreateMode::Resume` to the real `LogServer` —
/// deterministically exercising the race window between `resume_target` (`QueryJob`)
/// and `append_create_to_shard` (`AppendCreate`).
struct RaceProxy {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    on_resume_append: Arc<Mutex<Option<HookFn>>>,
    thread: Option<JoinHandle<()>>,
}

impl RaceProxy {
    fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let on_resume_append: Arc<Mutex<Option<HookFn>>> = Arc::new(Mutex::new(None));

        let stop_bg = Arc::clone(&stop);
        let hook_bg = Arc::clone(&on_resume_append);
        let thread = thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((client, _)) => {
                        let stop_c = Arc::clone(&stop_bg);
                        let hook_c = Arc::clone(&hook_bg);
                        conns.push(thread::spawn(move || {
                            proxy_conn(client, upstream, stop_c, hook_c);
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for h in conns {
                let _ = h.join();
            }
        });

        Self {
            addr,
            stop,
            on_resume_append,
            thread: Some(thread),
        }
    }

    fn arm_before_resume_append(&self, f: impl FnOnce() + Send + 'static) {
        *self.on_resume_append.lock().unwrap() = Some(Box::new(f));
    }
}

impl Drop for RaceProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn proxy_conn(
    mut client: TcpStream,
    upstream_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    on_resume_append: Arc<Mutex<Option<HookFn>>>,
) {
    let Ok(mut upstream) = TcpStream::connect(upstream_addr) else {
        return;
    };
    let _ = client.set_nodelay(true);
    let _ = upstream.set_nodelay(true);
    let _ = client.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = upstream.set_read_timeout(Some(Duration::from_secs(5)));

    while !stop.load(Ordering::Acquire) {
        let (hdr, msg) = match read_control_frame(&mut client) {
            Ok(pair) => pair,
            Err(rvisor_infra_log::rpc::RpcError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        };
        if let ControlMessage::AppendCreate { ref request, .. } = msg
            && request.flags.mode() == CreateMode::Resume
            && let Some(hook) = on_resume_append.lock().unwrap().take()
        {
            hook();
        }
        if write_control_frame(&mut upstream, hdr.correlation_id, &msg).is_err() {
            break;
        }
        let Ok((rhdr, reply)) = read_control_frame(&mut upstream) else {
            break;
        };
        if write_control_frame(&mut client, rhdr.correlation_id, &reply).is_err() {
            break;
        }
    }
}

struct Stack {
    shared: SharedShardLog,
    log: Option<LogServer>,
    proxy: Option<RaceProxy>,
    api: Option<ApiServer>,
    api_addr: SocketAddr,
}

impl Stack {
    fn start() -> Self {
        let shared = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let log = LogServer::bind("127.0.0.1:0", shared.clone()).unwrap();
        let proxy = RaceProxy::start(log.local_addr());
        let mut cfg = ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::RemoteLog(proxy.addr),
        );
        cfg.default_wait_timeout_ms = 500;
        let api = ApiServer::start(cfg).unwrap();
        let api_addr = api.local_addr();
        Self {
            shared,
            log: Some(log),
            proxy: Some(proxy),
            api: Some(api),
            api_addr,
        }
    }

    fn post(&self, path: &str, body: &str) -> (u16, String) {
        http(self.api_addr, "POST", path, body)
    }

    fn get(&self, path: &str) -> (u16, String) {
        http(self.api_addr, "GET", path, "")
    }

    fn place_and_stop(&self, job_id: JobId, epoch: u64, manifest: Digest) {
        self.place(job_id, epoch);
        self.shared
            .record_manifest_owner(job_id, manifest, 1)
            .unwrap();
        self.exit(job_id, epoch, ExitReason::Moved);
    }

    fn place(&self, job_id: JobId, epoch: u64) {
        let term = LeaderTerm(1);
        self.shared
            .append_placement(
                term,
                PlacementRecord {
                    record_version: RECORD_VERSION,
                    kind: PlacementKind::Assigned,
                    job_id,
                    worker_id: 7,
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(epoch),
                    network_id: 0,
                    egress_block: 0,
                    placed_at_unix_ms: 0,
                },
            )
            .unwrap();
    }

    fn exit(&self, job_id: JobId, epoch: u64, reason: ExitReason) {
        self.shared
            .append_exit(LeaderTerm(1), exit_record(job_id, epoch, reason))
            .unwrap();
    }
}

fn exit_record(job_id: JobId, epoch: u64, reason: ExitReason) -> ExitRecord {
    ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        worker_id: 7,
        attempt: Attempt(1),
        epoch: PlacementEpoch(epoch),
        exit_code: 0,
        reason,
        exited_at_unix_ms: 2_000 + epoch,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        if let Some(mut api) = self.api.take() {
            api.shutdown();
        }
        drop(self.proxy.take());
        if let Some(mut log) = self.log.take() {
            log.shutdown();
        }
    }
}

fn hex(digest: &[u8; 32]) -> String {
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn http(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    let (head, resp_body) = raw.split_once("\r\n\r\n").unwrap();
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, resp_body.to_owned())
}

fn job_id_of(body: &str) -> JobId {
    let needle = r#""job_id":""#;
    let start = body.find(needle).expect("job_id in response") + needle.len();
    let end = body[start..].find('"').unwrap() + start;
    body[start..end].parse::<JobId>().expect("job id text")
}

#[test]
fn digest_free_resume_racing_a_stop_conflicts_then_uses_the_stop_manifest() {
    let stack = Stack::start();
    let (status, body) = stack.post("/v1/sandboxes", "{}");
    assert_eq!(status, 201, "{body}");
    let job_id = job_id_of(&body);
    stack.place(job_id, 1);
    stack.shared.report_ready(ReadyReport {
        job_id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        ready: true,
        control_endpoint: String::new(),
        error_code: 0,
        error_message: String::new(),
    });
    let index = stack.shared.ping().2;
    let manifest = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0xA1; 32],
    );
    let shared = stack.shared.clone();
    stack
        .proxy
        .as_ref()
        .unwrap()
        .arm_before_resume_append(move || {
            shared
                .append_exit_with_result(
                    LeaderTerm(1),
                    exit_record(job_id, 1, ExitReason::Moved),
                    Some(manifest),
                )
                .unwrap();
        });

    let resume = format!(
        r#"{{"mode":"resume","job_id":"{job_id}","request_id":"00000000000000000000000000000432"}}"#
    );
    let (status, body) = stack.post("/v1/sandboxes", &resume);
    assert_eq!(status, 409, "{body}");
    assert!(body.contains(r#""error":"resume_conflict""#), "{body}");
    let stopped = stack.shared.query_job(job_id);
    assert_eq!(stopped.incarnation, 1);
    assert_eq!(stopped.current_snapshot(), Some(manifest.digest));
    assert_eq!(
        stopped.create_request.unwrap().flags.mode(),
        CreateMode::Create
    );
    assert_eq!(
        stack.shared.ping().2,
        index + 1,
        "only the stop was appended"
    );

    let (status, body) = stack.post("/v1/sandboxes", &resume);
    assert_eq!(status, 201, "{body}");
    let resumed = stack.shared.query_job(job_id);
    assert_eq!(resumed.incarnation, 2);
    let record = resumed.create_request.unwrap();
    assert_eq!(record.flags.mode(), CreateMode::Resume);
    assert_eq!(record.manifest_digest, manifest.digest);
}

#[test]
fn delayed_resume_after_cancel_returns_409_resume_conflict_and_does_not_revive() {
    let stack = Stack::start();
    let (status, body) = stack.post(
        "/v1/sandboxes",
        r#"{"request_id":"00000000000000000000000000000401"}"#,
    );
    assert_eq!(status, 201, "{body}");
    let job_id = job_id_of(&body);

    let m1 = [0xA1; 32];
    stack.place_and_stop(job_id, 1, m1);

    // Arm the race: right after the API reads the stopped job in `resume_target()` and before
    // its `AppendCreate(Resume)` hits the log, cancel the stopped job via `POST /terminate`.
    let shared_for_hook = stack.shared.clone();
    stack
        .proxy
        .as_ref()
        .unwrap()
        .arm_before_resume_append(move || {
            shared_for_hook
                .append_exit(
                    LeaderTerm(1),
                    ExitRecord {
                        record_version: RECORD_VERSION,
                        job_id,
                        worker_id: 7,
                        attempt: Attempt(1),
                        epoch: PlacementEpoch(1),
                        exit_code: 0,
                        reason: ExitReason::Killed,
                        exited_at_unix_ms: 3_000,
                        cpu_usec_total: 0,
                        mem_byte_ms_total: 0,
                    },
                )
                .unwrap();
        });

    let resume_body = format!(
        r#"{{"mode":"resume","job_id":"{}","manifest_digest":"{}","request_id":"00000000000000000000000000000402"}}"#,
        job_id,
        hex(&m1),
    );
    let (status, body) = stack.post("/v1/sandboxes", &resume_body);
    assert_eq!(status, 409, "{body}");
    assert!(body.contains(r#""error":"resume_conflict""#), "{body}");

    // The cancelled sandbox must remain exited with reason=killed.
    let (status, view) = stack.get(&format!("/v1/sandboxes/{}", job_id));
    assert_eq!(status, 200, "{view}");
    assert!(view.contains(r#""state":"exited""#), "{view}");
    assert!(view.contains(r#""reason":"killed""#), "{view}");
    assert_eq!(stack.shared.query_job(job_id).incarnation, 1);
}

#[test]
fn stale_delayed_resume_against_older_incarnation_returns_409_and_does_not_roll_back_to_m1() {
    let stack = Stack::start();
    let (status, body) = stack.post(
        "/v1/sandboxes",
        r#"{"request_id":"00000000000000000000000000000411"}"#,
    );
    assert_eq!(status, 201, "{body}");
    let job_id = job_id_of(&body);

    let m1 = [0x11; 32];
    let m2 = [0x22; 32];
    stack.place_and_stop(job_id, 1, m1);

    // Arm the race: right after the stale resume reads incarnation 1 (stopped at M1) and before
    // its `AppendCreate(Resume)` reaches the log, a competing resume wins (incarnation 2), runs
    // at epoch 2, and stops cleanly with newer snapshot M2.
    let shared_for_hook = stack.shared.clone();
    stack
        .proxy
        .as_ref()
        .unwrap()
        .arm_before_resume_append(move || {
            let q = shared_for_hook.query_job(job_id);
            let mut winning = q.create_request.unwrap();
            winning.request_id = [0x99; 16];
            winning.job_id = job_id;
            winning.manifest_digest = m1;
            winning.flags = winning.flags.with_resume_require_stopped(false);
            winning.flags = rvisor_protocol::CreateFlags::new(
                CreateMode::Resume,
                winning.flags.tier().unwrap(),
                winning.flags.preemption_outcome().unwrap(),
                winning.flags.region_pinned(),
            )
            .with_resume_require_stopped(true);
            winning.expected_incarnation = 1;
            shared_for_hook
                .append_create(Some(LeaderTerm(1)), winning, 3_000)
                .unwrap();
            shared_for_hook
                .append_placement(
                    LeaderTerm(1),
                    PlacementRecord {
                        record_version: RECORD_VERSION,
                        kind: PlacementKind::Assigned,
                        job_id,
                        worker_id: 7,
                        attempt: Attempt(1),
                        epoch: PlacementEpoch(2),
                        network_id: 0,
                        egress_block: 0,
                        placed_at_unix_ms: 0,
                    },
                )
                .unwrap();
            shared_for_hook
                .record_manifest_owner(job_id, m2, 2)
                .unwrap();
            shared_for_hook
                .append_exit(
                    LeaderTerm(1),
                    ExitRecord {
                        record_version: RECORD_VERSION,
                        job_id,
                        worker_id: 7,
                        attempt: Attempt(1),
                        epoch: PlacementEpoch(2),
                        exit_code: 0,
                        reason: ExitReason::Moved,
                        exited_at_unix_ms: 3_200,
                        cpu_usec_total: 0,
                        mem_byte_ms_total: 0,
                    },
                )
                .unwrap();
        });

    let stale_resume_body = format!(
        r#"{{"mode":"resume","job_id":"{}","manifest_digest":"{}","request_id":"00000000000000000000000000000412"}}"#,
        job_id,
        hex(&m1),
    );
    let (status, body) = stack.post("/v1/sandboxes", &stale_resume_body);
    assert_eq!(status, 409, "{body}");
    assert!(body.contains(r#""error":"resume_conflict""#), "{body}");

    // Job must remain stopped at incarnation 2 with snapshot M2, NOT rolled back to M1!
    let q = stack.shared.query_job(job_id);
    assert_eq!(q.state, rvisor_infra_log::JobState::Exited);
    assert_eq!(q.incarnation, 2);
    assert_eq!(q.last_snapshot, Some(m2));
    assert_eq!(q.exit.unwrap().reason, ExitReason::Moved);
}

/// The API reads a running sandbox, and the sandbox ends for good before the resume reaches
/// the log. The log decides: the resume is refused and nothing starts under the old id.
#[test]
fn a_terminal_exit_that_lands_while_a_resume_is_on_its_way_wins() {
    let stack = Stack::start();
    let (status, body) = stack.post(
        "/v1/sandboxes",
        r#"{"request_id":"00000000000000000000000000000421"}"#,
    );
    assert_eq!(status, 201, "{body}");
    let job_id = job_id_of(&body);
    stack.place(job_id, 1);

    let shared_for_hook = stack.shared.clone();
    stack
        .proxy
        .as_ref()
        .unwrap()
        .arm_before_resume_append(move || {
            shared_for_hook
                .append_exit(
                    LeaderTerm(1),
                    ExitRecord {
                        record_version: RECORD_VERSION,
                        job_id,
                        worker_id: 7,
                        attempt: Attempt(1),
                        epoch: PlacementEpoch(1),
                        exit_code: 0,
                        reason: ExitReason::Killed,
                        exited_at_unix_ms: 3_000,
                        cpu_usec_total: 0,
                        mem_byte_ms_total: 0,
                    },
                )
                .unwrap();
        });

    let (status, body) = stack.post(
        "/v1/sandboxes",
        &format!(
            r#"{{"mode":"resume","job_id":"{job_id}","request_id":"00000000000000000000000000000422"}}"#
        ),
    );
    assert_eq!(status, 409, "{body}");
    assert!(body.contains(r#""error":"resume_conflict""#), "{body}");

    let (status, view) = stack.get(&format!("/v1/sandboxes/{job_id}"));
    assert_eq!(status, 200, "{view}");
    assert!(view.contains(r#""state":"exited""#), "{view}");
    assert!(view.contains(r#""reason":"killed""#), "{view}");
    assert_eq!(stack.shared.query_job(job_id).incarnation, 1);
}
