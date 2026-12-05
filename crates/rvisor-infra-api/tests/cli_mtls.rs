#![forbid(unsafe_code)]

//! Black-box CLI and end-to-end mTLS 1.3 integration tests for `rvisor-infra-api`
//! (Phase 3B.5: `--tls-*` SVID mesh flags, `SIGHUP` zero-downtime leaf rotation,
//! fail-closed validation, independence from `--rpc-tls-*`, and `SIGTERM` clean shutdown).

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_api::mtls::{ApiMtlsConfig, ApiMtlsConnector};
use rvisor_infra_api::{ApiBackend, ApiConfig, ApiServer};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{
    DEFAULT_LOG_TLS_SERVER_NAME, LogClient, LogMtlsConfig, LogMtlsConnector, LogPeerRole,
    LogServer, ShardLog, SharedShardLog,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafSvid,
    MtlsTcpAcceptor, ParsedCert, PeerPolicy, RotatingSvidStore, SvidId, SvidPemPaths, SvidRole,
    SvidRoleKind, TwoLoopAuthority, build_mtls_server_config, now_unix_secs, write_svid_pem_files,
};
use rvisor_protocol::console::CONSOLE_UPGRADE_PROTOCOL;
use rvisor_protocol::{
    Attempt, ConsoleAttachResponse, ConsoleStatus, FrameHeader, HostArch, JobId, LeaderTerm,
    LeaseTerm, PROTOCOL_VERSION, PlacementEpoch, PlacementRecord, TerminateResponse,
    TerminateStatus, WorkerMessage,
};

const TRUST_DOMAIN: &str = "rvisor.internal";
const REGION: &str = "us-east-1";

fn temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("{prefix}-"))
        .tempdir()
        .expect("create temp dir")
}

struct ChildGuard(Child);

impl ChildGuard {
    fn id(&self) -> u32 {
        self.0.id()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.0.try_wait()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn bootstrap_authority(now: i64) -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap TwoLoopAuthority")
}

fn issue_leaf(auth: &TwoLoopAuthority, role: &SvidRole, now: i64) -> LeafSvid {
    let id = SvidId::from_role(TRUST_DOMAIN, role).expect("valid SvidId");
    auth.issue_leaf(&id, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("issue leaf SVID")
}

fn write_pems(auth: &TwoLoopAuthority, leaf: &LeafSvid, cert: &Path, key: &Path, bundle: &Path) {
    let paths = SvidPemPaths::new(cert, key, bundle, TRUST_DOMAIN);
    let trust_bundle = auth.trust_bundle_store().current();
    write_svid_pem_files(&paths, leaf, &trust_bundle).expect("write SVID PEM files");
}

fn leaf_serial(leaf: &LeafSvid) -> Vec<u8> {
    ParsedCert::from_der(leaf.cert_chain_der[0].as_ref())
        .expect("parse leaf cert DER")
        .serial
}

fn api_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rvisor-infra-api"))
}

fn sibling_log_bin() -> Option<PathBuf> {
    let api = api_bin();
    let dir = api.parent()?;
    let candidate = dir.join(format!("rvisor-infra-log{}", std::env::consts::EXE_SUFFIX));
    candidate.is_file().then_some(candidate)
}

fn wait_for_addr_file(path: &Path, child: &mut ChildGuard, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(raw) = fs::read_to_string(path) {
            let trimmed = raw.trim();
            if let Ok(addr) = trimmed.parse::<SocketAddr>() {
                return addr;
            }
        }
        if let Ok(Some(status)) = child.try_wait() {
            panic!("child exited prematurely ({status}) before writing addr file");
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for addr file {}", path.display());
}

fn wait_for_exit(child: &mut ChildGuard, timeout: Duration) -> ExitStatus {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return status;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for child process to exit");
}

#[cfg(unix)]
fn send_signal(pid: u32, sig: &str) {
    let status = Command::new("kill")
        .arg(sig)
        .arg(pid.to_string())
        .status()
        .expect("invoke kill");
    assert!(status.success(), "kill {sig} {pid} failed with {status}");
}

struct HttpResp {
    status: u16,
    body: String,
}

fn http_send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> HttpResp {
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect http");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");

    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes()).expect("write http req");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read http resp");
    let text = String::from_utf8_lossy(&raw);
    let (head, resp_body) = text.split_once("\r\n\r\n").unwrap_or((text.as_ref(), ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    HttpResp {
        status,
        body: resp_body.to_owned(),
    }
}

/// Mock worker listening over SPIFFE mTLS 1.3 (accepting only `SvidRoleKind::Api` in `REGION`).
/// Records every verified peer leaf certificate serial and handles `TerminateRequest` and
/// `ConsoleAttachRequest` (echoing console payload bytes back to the caller).
struct MockMtlsWorker {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    observed_serials: Arc<Mutex<Vec<Vec<u8>>>>,
    rejected_handshakes: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl MockMtlsWorker {
    fn start(auth: &TwoLoopAuthority, worker_leaf: &LeafSvid) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock mTLS worker");
        let addr = listener.local_addr().expect("local addr");
        listener.set_nonblocking(true).expect("set nonblocking");

        let resolver = Arc::new(RotatingSvidStore::new(worker_leaf).expect("worker resolver"));
        let bundle = auth.trust_bundle_store();
        let policy = PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Api]);
        let server_cfg = build_mtls_server_config(resolver, bundle, policy).expect("server cfg");
        let acceptor =
            MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(Duration::from_secs(5));

        let stop = Arc::new(AtomicBool::new(false));
        let observed_serials = Arc::new(Mutex::new(Vec::new()));
        let rejected_handshakes = Arc::new(AtomicU64::new(0));

        let t_stop = Arc::clone(&stop);
        let t_serials = Arc::clone(&observed_serials);
        let t_rejected = Arc::clone(&rejected_handshakes);

        let handle = thread::Builder::new()
            .name("mock-mtls-worker".into())
            .spawn(move || {
                while !t_stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((tcp, _)) => {
                            let _ = tcp.set_nonblocking(false);
                            match acceptor.accept(tcp) {
                                Ok(mut tls_stream) => {
                                    let _ = tls_stream
                                        .get_ref()
                                        .set_read_timeout(Some(Duration::from_secs(5)));
                                    let _ = tls_stream
                                        .get_ref()
                                        .set_write_timeout(Some(Duration::from_secs(5)));

                                    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
                                    if tls_stream.read_exact(&mut hdr_buf).is_err() {
                                        continue;
                                    }
                                    let Ok(hdr) = FrameHeader::decode(&hdr_buf) else {
                                        continue;
                                    };
                                    let mut full = Vec::with_capacity(
                                        FrameHeader::WIRE_LEN + hdr.payload_len as usize,
                                    );
                                    full.extend_from_slice(&hdr_buf);
                                    let mut payload = vec![0u8; hdr.payload_len as usize];
                                    if tls_stream.read_exact(&mut payload).is_err() {
                                        continue;
                                    }
                                    full.extend_from_slice(&payload);
                                    let Ok((_, msg)) = WorkerMessage::decode_frame(&full) else {
                                        continue;
                                    };

                                    match msg {
                                        WorkerMessage::TerminateRequest(req) => {
                                            let reply = WorkerMessage::TerminateResponse(
                                                TerminateResponse {
                                                    job_id: req.job_id,
                                                    status: TerminateStatus::Delivered,
                                                },
                                            );
                                            if let Ok(frame) = reply.encode_frame_with_version(
                                                PROTOCOL_VERSION,
                                                hdr.correlation_id,
                                            ) {
                                                let _ = tls_stream.write_all(&frame);
                                                let _ = tls_stream.flush();
                                            }
                                            let (conn, _tcp) = tls_stream.into_inner();
                                            if let Some(certs) = conn.peer_certificates()
                                                && let Ok(parsed) =
                                                    ParsedCert::from_der(certs[0].as_ref())
                                            {
                                                t_serials.lock().unwrap().push(parsed.serial);
                                            }
                                        }
                                        WorkerMessage::ConsoleAttachRequest(req) => {
                                            let reply = WorkerMessage::ConsoleAttachResponse(
                                                ConsoleAttachResponse {
                                                    job_id: req.job_id,
                                                    status: ConsoleStatus::Ok,
                                                },
                                            );
                                            if let Ok(frame) = reply.encode_frame_with_version(
                                                PROTOCOL_VERSION,
                                                hdr.correlation_id,
                                            ) {
                                                let _ = tls_stream.write_all(&frame);
                                                let _ = tls_stream.flush();
                                            }
                                            // Echo one chunk back over mTLS then close cleanly.
                                            let mut echo = [0u8; 64];
                                            if let Ok(n) = tls_stream.read(&mut echo)
                                                && n > 0
                                            {
                                                let _ = tls_stream.write_all(&echo[..n]);
                                                let _ = tls_stream.flush();
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                Err(_) => {
                                    t_rejected.fetch_add(1, Ordering::AcqRel);
                                }
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            })
            .expect("spawn mock mTLS worker");

        Self {
            addr,
            stop,
            observed_serials,
            rejected_handshakes,
            thread: Some(handle),
        }
    }

    fn observed_serials(&self) -> Vec<Vec<u8>> {
        self.observed_serials.lock().unwrap().clone()
    }

    fn rejected_handshakes(&self) -> u64 {
        self.rejected_handshakes.load(Ordering::Acquire)
    }
}

impl Drop for MockMtlsWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

#[allow(dead_code)]
enum LogHandle {
    Subprocess(ChildGuard),
    InProcess(LogServer),
}

fn start_mtls_log(
    dir: &Path,
    auth: &TwoLoopAuthority,
    log_leaf: &LeafSvid,
) -> (SocketAddr, LogHandle) {
    if let Some(log_bin) = sibling_log_bin() {
        let log_cert = dir.join("log.crt");
        let log_key = dir.join("log.key");
        let bundle = dir.join("bundle.pem");
        write_pems(auth, log_leaf, &log_cert, &log_key, &bundle);

        let log_state = dir.join("log-state");
        let log_addr_file = dir.join("log.addr");
        let child = Command::new(&log_bin)
            .args([
                "--listen",
                "127.0.0.1:0",
                "--state-dir",
                log_state.to_str().unwrap(),
                "--addr-file",
                log_addr_file.to_str().unwrap(),
                "--shard-id",
                "0",
                "--tls-cert",
                log_cert.to_str().unwrap(),
                "--tls-key",
                log_key.to_str().unwrap(),
                "--tls-trust-bundle",
                bundle.to_str().unwrap(),
                "--tls-trust-domain",
                TRUST_DOMAIN,
                "--tls-region",
                REGION,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-infra-log");
        let mut guard = ChildGuard(child);
        let addr = wait_for_addr_file(&log_addr_file, &mut guard, Duration::from_secs(10));
        (addr, LogHandle::Subprocess(guard))
    } else {
        let resolver = Arc::new(RotatingSvidStore::new(log_leaf).expect("log resolver"));
        let trust_bundle = auth.trust_bundle_store();
        let mtls_cfg =
            LogMtlsConfig::from_rotating_stores(TRUST_DOMAIN, REGION, resolver, trust_bundle)
                .with_expected_shard("shard-0")
                .with_allowed_roles(LogPeerRole::control_plane());
        let shared = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let srv = LogServer::bind_with_mtls("127.0.0.1:0", shared, mtls_cfg)
            .expect("bind in-process mTLS log");
        let addr = srv.local_addr();
        (addr, LogHandle::InProcess(srv))
    }
}

#[cfg(unix)]
#[test]
fn cli_mtls_end_to_end_log_worker_sighup_rotation_and_sigterm() {
    let dir = temp_dir("rvisor-api-cli-mtls-e2e");
    let now = now_unix_secs();
    let auth = bootstrap_authority(now);

    let log_leaf = issue_leaf(
        &auth,
        &SvidRole::Log {
            region: REGION.into(),
            shard: "shard-0".into(),
            node: "n1".into(),
        },
        now,
    );
    let worker_leaf = issue_leaf(&auth, &SvidRole::worker(REGION, "w-42"), now);
    let sched_leaf = issue_leaf(&auth, &SvidRole::scheduler(REGION, "sched-1"), now);
    let api_leaf_v1 = issue_leaf(&auth, &SvidRole::api(REGION, "api-1"), now);
    let serial_v1 = leaf_serial(&api_leaf_v1);

    let (log_addr, _log_handle) = start_mtls_log(dir.path(), &auth, &log_leaf);
    let mock_worker = MockMtlsWorker::start(&auth, &worker_leaf);

    // Write API SVID PEMs to disk.
    let api_cert = dir.path().join("api.crt");
    let api_key = dir.path().join("api.key");
    let api_bundle = dir.path().join("api-bundle.pem");
    write_pems(&auth, &api_leaf_v1, &api_cert, &api_key, &api_bundle);

    // Spawn real `rvisor-infra-api --log <mtls-log> --tls-*`.
    let api_addr_file = dir.path().join("api.addr");
    let api_child = Command::new(api_bin())
        .args([
            "--listen",
            "127.0.0.1:0",
            "--log",
            &log_addr.to_string(),
            "--addr-file",
            api_addr_file.to_str().unwrap(),
            "--tls-cert",
            api_cert.to_str().unwrap(),
            "--tls-key",
            api_key.to_str().unwrap(),
            "--tls-trust-bundle",
            api_bundle.to_str().unwrap(),
            "--tls-trust-domain",
            TRUST_DOMAIN,
            "--tls-region",
            REGION,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rvisor-infra-api");
    let mut api_guard = ChildGuard(api_child);
    let api_addr = wait_for_addr_file(&api_addr_file, &mut api_guard, Duration::from_secs(10));

    // 1. POST /v1/sandboxes creates a job in the mTLS log, GET reads it back (JSON-only).
    let created = http_send(
        api_addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "cli-mtls-create-1"),
        ],
        "{}",
    );
    assert_eq!(created.status, 201, "create body={}", created.body);
    assert!(
        created.body.contains(r#""job_id":"job-0000000000000001""#),
        "unexpected create body: {}",
        created.body
    );

    let fetched = http_send(
        api_addr,
        "GET",
        "/v1/sandboxes/job-0000000000000001",
        &[],
        "",
    );
    assert_eq!(fetched.status, 200, "get body={}", fetched.body);
    assert!(
        fetched.body.contains(r#""job_id":"job-0000000000000001""#),
        "unexpected get body: {}",
        fetched.body
    );

    // 2. Register mock mTLS worker and place job 0:1 on it via an mTLS scheduler LogClient.
    let sched_resolver = Arc::new(RotatingSvidStore::new(&sched_leaf).expect("sched resolver"));
    let sched_bundle = auth.trust_bundle_store();
    let sched_log_conn = LogMtlsConnector::from_rotating_stores(
        TRUST_DOMAIN,
        REGION,
        Some("shard-0".into()),
        sched_resolver,
        sched_bundle,
    )
    .expect("sched log connector");
    let mut log_client = LogClient::connect_with_mtls(
        log_addr,
        Duration::from_secs(5),
        &sched_log_conn,
        DEFAULT_LOG_TLS_SERVER_NAME,
    )
    .expect("connect mTLS log as scheduler");
    let (_, term, _) = log_client.ping().expect("ping mTLS log");
    log_client
        .register_worker(WorkerSummary {
            worker_id: 42,
            identity: "w-42".into(),
            spiffe_uri: String::new(),
            listen_addr: mock_worker.addr.to_string(),
            tunnel_addr: String::new(),
            arch: HostArch::X86_64,
            lease_term: LeaseTerm(7),
            total_cpu_millis: 8000,
            free_cpu_millis: 6000,
            total_memory_mib: 16384,
            free_memory_mib: 12288,
            reclaimable: false,
            draining: false,
            active_jobs: 1,
        })
        .expect("register mock worker");
    let _ = log_client
        .append_placement(
            term,
            PlacementRecord::assigned(
                JobId::new(0, 1),
                42,
                Attempt(1),
                PlacementEpoch(1),
                0,
                0,
                1_000,
            ),
        )
        .expect("append placement RPC")
        .expect("append placement outcome");

    // 3. POST /v1/sandboxes/<id>/terminate reaches the mTLS worker over mTLS 1.3 with v1 leaf.
    let term1 = http_send(
        api_addr,
        "POST",
        "/v1/sandboxes/job-0000000000000001/terminate",
        &[("Content-Type", "application/json")],
        r#"{"grace_ms":1000}"#,
    );
    assert_eq!(term1.status, 200, "terminate1 body={}", term1.body);
    assert!(
        term1.body.contains(r#""status":"delivered""#),
        "unexpected terminate1 body: {}",
        term1.body
    );
    let serials_before = mock_worker.observed_serials();
    assert_eq!(serials_before, vec![serial_v1.clone()]);

    // 4. Verify plaintext and wrong-role peers are rejected by the mTLS worker listener.
    let rejected_before = mock_worker.rejected_handshakes();
    {
        let mut plain = TcpStream::connect_timeout(&mock_worker.addr, Duration::from_secs(2))
            .expect("plain tcp connect");
        let _ = plain.write_all(b"RVSPnot-tls-at-all");
        let _ = plain.flush();
        let mut buf = [0u8; 16];
        let _ = plain.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = plain.read(&mut buf);
    }
    let wrong_role_connector = ApiMtlsConnector::new(
        ApiMtlsConfig::new(
            TRUST_DOMAIN,
            Arc::new(RotatingSvidStore::new(&worker_leaf).expect("wrong role resolver")),
            auth.trust_bundle_store(),
        )
        .with_region(REGION),
    )
    .expect("wrong role connector");
    // In TLS 1.3 the server validates the client cert after ClientFinished and responds with a
    // TLS alert; either connect_worker fails immediately or the first read sees the alert/EOF.
    match wrong_role_connector.connect_worker(mock_worker.addr, TRUST_DOMAIN) {
        Err(_) => {}
        Ok((mut stream, _)) => {
            let _ = stream
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 16];
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => {}
                Ok(n) => panic!(
                    "worker-role client unexpectedly received {n} bytes from Api-only mTLS worker"
                ),
            }
        }
    }
    let wait_rej = Instant::now() + Duration::from_secs(3);
    while mock_worker.rejected_handshakes() < rejected_before + 2 && Instant::now() < wait_rej {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        mock_worker.rejected_handshakes() >= rejected_before + 2,
        "expected mock worker to reject plaintext and wrong-role handshakes"
    );

    // 5. Overwrite API leaf PEMs on disk, send SIGHUP, and verify rotated leaf serial is presented.
    let api_leaf_v2 = issue_leaf(&auth, &SvidRole::api(REGION, "api-1"), now + 10);
    let serial_v2 = leaf_serial(&api_leaf_v2);
    assert_ne!(
        serial_v1, serial_v2,
        "rotated leaf must have distinct serial"
    );
    write_pems(&auth, &api_leaf_v2, &api_cert, &api_key, &api_bundle);

    send_signal(api_guard.id(), "-HUP");

    let rotate_deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_v2 = false;
    while Instant::now() < rotate_deadline {
        let term2 = http_send(
            api_addr,
            "POST",
            "/v1/sandboxes/job-0000000000000001/terminate",
            &[("Content-Type", "application/json")],
            r#"{"grace_ms":1000}"#,
        );
        assert_eq!(term2.status, 200, "terminate2 body={}", term2.body);
        if mock_worker
            .observed_serials()
            .last()
            .is_some_and(|s| s == &serial_v2)
        {
            saw_v2 = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        saw_v2,
        "API did not present rotated v2 leaf serial after SIGHUP; observed={:?}",
        mock_worker.observed_serials()
    );

    // Subsequent log create after SIGHUP continues working cleanly.
    let created2 = http_send(
        api_addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "cli-mtls-create-2"),
        ],
        "{}",
    );
    assert_eq!(created2.status, 201, "create2 body={}", created2.body);

    // 6. Send SIGTERM and verify clean exit 0.
    send_signal(api_guard.id(), "-TERM");
    let status = wait_for_exit(&mut api_guard, Duration::from_secs(5));
    assert!(
        status.success(),
        "expected clean exit 0 on SIGTERM, got {status}"
    );
}

#[test]
fn cli_mtls_fail_closed_negative_cases() {
    let dir = temp_dir("rvisor-api-cli-mtls-neg");
    let now = now_unix_secs();
    let auth = bootstrap_authority(now);

    let api_leaf = issue_leaf(&auth, &SvidRole::api(REGION, "api-1"), now);
    let worker_leaf = issue_leaf(&auth, &SvidRole::worker(REGION, "w-1"), now);
    let wrong_region_leaf = issue_leaf(&auth, &SvidRole::api("eu-west-1", "api-eu"), now);

    let api_cert = dir.path().join("api.crt");
    let api_key = dir.path().join("api.key");
    let bundle = dir.path().join("bundle.pem");
    write_pems(&auth, &api_leaf, &api_cert, &api_key, &bundle);

    let worker_cert = dir.path().join("worker.crt");
    let worker_key = dir.path().join("worker.key");
    write_pems(&auth, &worker_leaf, &worker_cert, &worker_key, &bundle);

    let eu_cert = dir.path().join("eu.crt");
    let eu_key = dir.path().join("eu.key");
    write_pems(&auth, &wrong_region_leaf, &eu_cert, &eu_key, &bundle);

    let state_dir = dir.path().join("state");

    let run_expect_fail = |args: &[&str], label: &str| {
        let child = Command::new(api_bin())
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {label}: {e}"));
        let mut guard = ChildGuard(child);
        let status = wait_for_exit(&mut guard, Duration::from_secs(5));
        assert!(
            !status.success(),
            "expected non-zero exit for {label}, got {status}"
        );
    };

    // 1. Partial --tls-* flags (missing --tls-region).
    run_expect_fail(
        &[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--tls-cert",
            api_cert.to_str().unwrap(),
            "--tls-key",
            api_key.to_str().unwrap(),
            "--tls-trust-bundle",
            bundle.to_str().unwrap(),
            "--tls-trust-domain",
            TRUST_DOMAIN,
        ],
        "partial --tls-* flags",
    );

    // 2. --tls-log-shard without --tls-*.
    run_expect_fail(
        &[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--tls-log-shard",
            "shard-0",
        ],
        "--tls-log-shard without --tls-*",
    );

    // 3. Non-Api leaf SVID (Worker role).
    run_expect_fail(
        &[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--tls-cert",
            worker_cert.to_str().unwrap(),
            "--tls-key",
            worker_key.to_str().unwrap(),
            "--tls-trust-bundle",
            bundle.to_str().unwrap(),
            "--tls-trust-domain",
            TRUST_DOMAIN,
            "--tls-region",
            REGION,
        ],
        "non-Api leaf SVID",
    );

    // 4. Wrong-region leaf SVID.
    run_expect_fail(
        &[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--tls-cert",
            eu_cert.to_str().unwrap(),
            "--tls-key",
            eu_key.to_str().unwrap(),
            "--tls-trust-bundle",
            bundle.to_str().unwrap(),
            "--tls-trust-domain",
            TRUST_DOMAIN,
            "--tls-region",
            REGION,
        ],
        "wrong-region leaf SVID",
    );

    // 5. Removed --public-only-no-internal flag is rejected.
    run_expect_fail(
        &[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--public-only-no-internal",
        ],
        "removed --public-only-no-internal flag",
    );
}

#[cfg(unix)]
#[test]
fn cli_rpc_tls_is_independent_from_svid_mtls() {
    let dir = temp_dir("rvisor-api-rpc-tls-indep");
    let now = now_unix_secs();
    let auth = bootstrap_authority(now);
    let edge_leaf = issue_leaf(&auth, &SvidRole::api(REGION, "rpc-edge"), now);
    let rpc_cert = dir.path().join("rpc.crt");
    let rpc_key = dir.path().join("rpc.key");
    let bundle = dir.path().join("bundle.pem");
    write_pems(&auth, &edge_leaf, &rpc_cert, &rpc_key, &bundle);

    let state_dir = dir.path().join("state");
    let addr_file = dir.path().join("api.addr");
    let child = Command::new(api_bin())
        .args([
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--addr-file",
            addr_file.to_str().unwrap(),
            "--rpc-listen",
            "127.0.0.1:0",
            "--rpc-tls-cert",
            rpc_cert.to_str().unwrap(),
            "--rpc-tls-key",
            rpc_key.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn api with --rpc-tls-* only");
    let mut guard = ChildGuard(child);
    let addr = wait_for_addr_file(&addr_file, &mut guard, Duration::from_secs(10));

    let health = http_send(addr, "GET", "/healthz", &[], "");
    assert_eq!(health.status, 200);

    send_signal(guard.id(), "-TERM");
    let status = wait_for_exit(&mut guard, Duration::from_secs(5));
    assert!(status.success(), "expected clean exit 0, got {status}");
}

#[test]
fn mtls_console_attach_bidirectional_relay_does_not_deadlock() {
    let now = now_unix_secs();
    let auth = bootstrap_authority(now);
    let worker_leaf = issue_leaf(&auth, &SvidRole::worker(REGION, "w-console"), now);
    let api_leaf = issue_leaf(&auth, &SvidRole::api(REGION, "api-console"), now);

    let mock_worker = MockMtlsWorker::start(&auth, &worker_leaf);
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    shared_log.register_worker(WorkerSummary {
        worker_id: 99,
        identity: "w-console".into(),
        spiffe_uri: String::new(),
        listen_addr: mock_worker.addr.to_string(),
        tunnel_addr: String::new(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(3),
        total_cpu_millis: 4000,
        free_cpu_millis: 2000,
        total_memory_mib: 8192,
        free_memory_mib: 4096,
        reclaimable: false,
        draining: false,
        active_jobs: 1,
    });

    let api_mtls = Arc::new(
        ApiMtlsConnector::new(
            ApiMtlsConfig::new(
                TRUST_DOMAIN,
                Arc::new(RotatingSvidStore::new(&api_leaf).expect("api resolver")),
                auth.trust_bundle_store(),
            )
            .with_region(REGION),
        )
        .expect("api mtls connector"),
    );

    let mut api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shared_log.clone()),
        )
        .with_worker_mtls(api_mtls),
    )
    .expect("start api");
    let addr = api.local_addr();

    let created = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "mtls-console-1"),
        ],
        "{}",
    );
    assert_eq!(created.status, 201, "create body={}", created.body);
    shared_log
        .append_placement(
            LeaderTerm(1),
            PlacementRecord::assigned(
                JobId::new(0, 1),
                99,
                Attempt(1),
                PlacementEpoch(1),
                0,
                0,
                1_000,
            ),
        )
        .expect("append placement");

    // Perform HTTP/1.1 Upgrade to rvisor-console/1 and exchange bytes bidirectionally over mTLS.
    let mut client = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    client
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");
    let req = format!(
        "GET /v1/sandboxes/job-0000000000000001/attach HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: {CONSOLE_UPGRADE_PROTOCOL}\r\n\r\n"
    );
    client.write_all(req.as_bytes()).expect("write upgrade req");

    let mut resp_buf = Vec::new();
    let mut byte = [0u8; 1];
    while !resp_buf.ends_with(b"\r\n\r\n") {
        let n = client.read(&mut byte).expect("read upgrade header");
        assert!(n > 0, "unexpected EOF reading upgrade headers");
        resp_buf.push(byte[0]);
    }
    let header_str = String::from_utf8_lossy(&resp_buf);
    assert!(
        header_str.starts_with("HTTP/1.1 101"),
        "expected 101 Switching Protocols, got: {header_str}"
    );

    let payload = b"hello-mtls-console";
    client.write_all(payload).expect("write console payload");
    let mut echoed = vec![0u8; payload.len()];
    client
        .read_exact(&mut echoed)
        .expect("read echoed console payload over mTLS relay");
    assert_eq!(&echoed, payload);

    drop(client);
    api.shutdown();
}
