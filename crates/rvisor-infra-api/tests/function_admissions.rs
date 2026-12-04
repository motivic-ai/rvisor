#![forbid(unsafe_code)]

//! Black-box HTTP integration tests for `POST /v1/functions/<name>/admissions`,
//! the per-revision admission hold on `POST /v1/internal/functions/scale`,
//! and per-revision admission counters in `GET /v1/functions/<name>/status`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_infra_api::{
    ADMISSION_HOLD, ADMISSION_SAMPLE_STALE, ADMISSION_VALID, ApiBackend, ApiConfig, ApiServer,
    MAX_ADMISSION_COUNT, MAX_FUNCTION_MAX_QUEUED, TenantQuotaMode, TenantRecord, TenantRegistry,
};
use rvisor_infra_log::rpc::{
    ControlMessage, RpcError, WorkerSummary, read_control_frame, write_control_frame,
};
use rvisor_infra_log::{JobState, LogServer, ReadyReport, ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, FrameHeader, HostArch, JobId, JobKind, LeaderTerm, LeaseTerm,
    PlacementEpoch, PlacementRecord, RECORD_VERSION, TerminateRequest, TerminateResponse,
    TerminateStatus, WorkerMessage,
};

const ADMIN_KEY: &str = "fn-admissions-admin-secret";
const SPEC_HEX_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SPEC_HEX_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BASE_UNIX_MS: u64 = 1_700_000_000_000;

fn send_raw(
    addr: SocketAddr,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: Option<&str>,
) -> (u16, String, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let auth_hdr = auth.map_or(String::new(), |a| format!("Authorization: Bearer {a}\r\n"));
    let body_str = body.unwrap_or("");
    let ct_hdr = if body.is_some() {
        "Content-Type: application/json\r\n"
    } else {
        ""
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth_hdr}{ct_hdr}\
         Accept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_str}",
        body_str.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).unwrap();
    let status = resp
        .split_whitespace()
        .nth(1)
        .expect("HTTP status code")
        .parse()
        .expect("numeric status");
    let (headers, resp_body) = resp.split_once("\r\n\r\n").unwrap_or(("", ""));
    (status, headers.to_owned(), resp_body.to_owned())
}

fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: Option<&str>,
) -> (u16, String) {
    let (status, _, body) = send_raw(addr, method, path, auth, body);
    (status, body)
}

fn header_value<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

fn status_revision_item(body: &str, revision: u64) -> &str {
    let trimmed = body.trim();
    let prefix = r#""revisions":["#;
    let start = trimmed.find(prefix).expect("revisions array") + prefix.len();
    let arr = trimmed[start..]
        .strip_suffix("]}")
        .expect("revisions suffix");
    let needle = format!(r#""revision":{revision}"#);
    arr.split("},{")
        .find(|item| item.contains(&needle))
        .unwrap_or_else(|| panic!("missing revision {revision} in {body}"))
}

fn extract_u64_field(item: &str, key: &str) -> u64 {
    let needle = format!(r#""{key}":"#);
    let rest = item
        .split_once(&needle)
        .unwrap_or_else(|| panic!("missing `{key}` in {item}"))
        .1;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits
        .parse()
        .unwrap_or_else(|_| panic!("non-numeric `{key}` in {item}"))
}

struct MockTerminateWorker {
    addr: SocketAddr,
    received: Arc<Mutex<Vec<TerminateRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockTerminateWorker {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock worker");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let received = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let recv_c = Arc::clone(&received);
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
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
                        let Ok((_, msg)) = WorkerMessage::decode_frame(&full) else {
                            continue;
                        };
                        if let WorkerMessage::TerminateRequest(req) = msg {
                            recv_c.lock().unwrap().push(req);
                            let reply = WorkerMessage::TerminateResponse(TerminateResponse {
                                job_id: req.job_id,
                                status: TerminateStatus::Delivered,
                            });
                            let wire = reply
                                .encode_frame(hdr.correlation_id)
                                .expect("encode TerminateResponse");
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

        Self {
            addr,
            received,
            stop,
            handle: Some(handle),
        }
    }

    fn take_received(&self) -> Vec<TerminateRequest> {
        std::mem::take(&mut *self.received.lock().unwrap())
    }
}

impl Drop for MockTerminateWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct AdmissionHarness {
    api: ApiServer,
    log: SharedShardLog,
    worker: MockTerminateWorker,
    clock: Arc<AtomicU64>,
    key_a: String,
    key_b: String,
}

impl AdmissionHarness {
    fn start() -> Self {
        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let worker = MockTerminateWorker::start();
        log.register_worker(WorkerSummary {
            worker_id: 42,
            identity: "fn-admit-worker-42".into(),
            listen_addr: worker.addr.to_string(),
            arch: HostArch::X86_64,
            lease_term: LeaseTerm(7),
            total_cpu_millis: 16_000,
            free_cpu_millis: 16_000,
            total_memory_mib: 32_768,
            free_memory_mib: 32_768,
            reclaimable: false,
            draining: false,
            active_jobs: 0,
            tunnel_addr: String::new(),
        });

        let tenants = TenantRegistry::new();
        tenants
            .create_tenant(TenantRecord::new(1, "tenant-a", TenantQuotaMode::HomeShard))
            .unwrap();
        tenants
            .create_tenant(TenantRecord::new(2, "tenant-b", TenantQuotaMode::HomeShard))
            .unwrap();
        let key_a = tenants.issue_api_key(1, "k-a").unwrap().plaintext_key;
        let key_b = tenants.issue_api_key(2, "k-b").unwrap().plaintext_key;

        let clock = Arc::new(AtomicU64::new(BASE_UNIX_MS));
        let clock_fn = Arc::clone(&clock);
        let cfg = ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_tenants(tenants)
        .with_terminate_wait_timeout(Duration::from_millis(100))
        .with_clock(Arc::new(move || clock_fn.load(Ordering::Acquire)));

        let api = ApiServer::start(cfg).expect("start api");
        Self {
            api,
            log,
            worker,
            clock,
            key_a,
            key_b,
        }
    }

    fn set_now_ms(&self, now_ms: u64) {
        self.clock.store(now_ms, Ordering::Release);
    }

    fn place_and_ready(&self, job_id: JobId) {
        self.log
            .append_placement(
                LeaderTerm(1),
                PlacementRecord::assigned(job_id, 42, Attempt(1), PlacementEpoch(1), 0, 0, 0),
            )
            .expect("append placement");
        self.log.report_ready(ReadyReport {
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            ready: true,
            control_endpoint: format!(
                "unix:///tmp/fn-admit-{}-{}.sock",
                job_id.shard, job_id.sequence
            ),
            error_code: 0,
            error_message: String::new(),
        });
    }

    fn exit_job(&self, job_id: JobId) {
        self.log
            .append_exit(
                LeaderTerm(1),
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    reason: ExitReason::Exited,
                    worker_id: 42,
                    epoch: PlacementEpoch(1),
                    attempt: Attempt(1),
                    exit_code: 0,
                    exited_at_unix_ms: self.clock.load(Ordering::Acquire),
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
            )
            .expect("append exit");
    }

    fn scale_with_sample(
        &self,
        tenant_id: u64,
        name: &str,
        revision: u64,
        desired: u32,
        queued: u64,
        sampled_at_unix_ms: u64,
    ) -> (u16, String) {
        let body = format!(
            r#"{{"tenant_id":{tenant_id},"name":"{name}","revision":{revision},"desired_replicas":{desired},"sample":{{"queued":{queued},"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":{sampled_at_unix_ms}}}}}"#
        );
        send(
            self.api.local_addr(),
            "POST",
            "/v1/internal/functions/scale",
            Some(ADMIN_KEY),
            Some(&body),
        )
    }

    fn admit(&self, name: &str, key: &str, count: u64) -> (u16, String) {
        let body = format!(r#"{{"count":{count}}}"#);
        send(
            self.api.local_addr(),
            "POST",
            &format!("/v1/functions/{name}/admissions"),
            Some(key),
            Some(&body),
        )
    }

    fn status(&self, name: &str, key: &str) -> (u16, String) {
        send(
            self.api.local_addr(),
            "GET",
            &format!("/v1/functions/{name}/status"),
            Some(key),
            None,
        )
    }
}

struct ExpireCreatesProxy {
    addr: SocketAddr,
    create_attempts: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl ExpireCreatesProxy {
    fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind expire proxy");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let create_attempts = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let attempts_c = Arc::clone(&create_attempts);
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut client, _)) => {
                        let attempts = Arc::clone(&attempts_c);
                        let stop_conn = Arc::clone(&stop_c);
                        conns.push(thread::spawn(move || {
                            let Ok(mut up) = TcpStream::connect(upstream) else {
                                return;
                            };
                            let _ = client.set_nodelay(true);
                            let _ = up.set_nodelay(true);
                            let _ = client.set_read_timeout(Some(Duration::from_millis(200)));
                            let _ = up.set_read_timeout(Some(Duration::from_secs(5)));
                            while !stop_conn.load(Ordering::Acquire) {
                                let (hdr, mut msg) = match read_control_frame(&mut client) {
                                    Ok(pair) => pair,
                                    Err(RpcError::Io(e))
                                        if e.kind() == std::io::ErrorKind::WouldBlock
                                            || e.kind() == std::io::ErrorKind::TimedOut =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                };
                                if let ControlMessage::AppendCreate {
                                    ref request,
                                    ref mut now_unix_ms,
                                    ..
                                } = msg
                                {
                                    attempts.fetch_add(1, Ordering::AcqRel);
                                    *now_unix_ms = request.deadline_unix_ms.saturating_add(1);
                                }
                                if write_control_frame(&mut up, hdr.correlation_id, &msg).is_err() {
                                    break;
                                }
                                let Ok((rhdr, reply)) = read_control_frame(&mut up) else {
                                    break;
                                };
                                if write_control_frame(&mut client, rhdr.correlation_id, &reply)
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for c in conns {
                let _ = c.join();
            }
        });

        Self {
            addr,
            create_attempts,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for ExpireCreatesProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn cold_admission_starts_one_replica_handles_fifty_concurrent_and_becomes_warm() {
    let h = AdmissionHarness::start();
    let addr = h.api.local_addr();

    // Create a cold function with min_replicas=0.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"cold-fn","spec_digest":"{SPEC_HEX_A}","queue_object_id":501,"min_replicas":0,"max_replicas":8}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");
    assert!(h.log.list_jobs().is_empty());

    // First cold admission starts exactly one replica and answers valid_for_ms=0.
    let (st, resp) = h.admit("cold-fn", &h.key_a, 3);
    assert_eq!(st, 200, "body={resp}");
    assert_eq!(extract_u64_field(&resp, "revision"), 1, "body={resp}");
    assert_eq!(
        extract_u64_field(&resp, "queue_object_id"),
        501,
        "body={resp}"
    );
    assert_eq!(extract_u64_field(&resp, "ready_replicas"), 0, "body={resp}");
    assert_eq!(
        extract_u64_field(&resp, "starting_replicas"),
        1,
        "body={resp}"
    );
    assert_eq!(extract_u64_field(&resp, "valid_for_ms"), 0, "body={resp}");
    assert!(
        !resp.contains("queue_name"),
        "record holds no queue_name; response must not invent one: {resp}"
    );

    let jobs = h.log.list_jobs();
    assert_eq!(jobs.len(), 1);
    let cold_job = jobs[0].job_id;
    let create_req = h.log.query_job(cold_job).create_request.unwrap();
    assert_eq!(create_req.kind, JobKind::Function);
    assert_eq!(create_req.spec_digest, [0xAA; 32]);

    // Second admission while replica is still starting starts nothing extra.
    let (st, resp2) = h.admit("cold-fn", &h.key_a, 2);
    assert_eq!(st, 200, "body={resp2}");
    assert_eq!(
        extract_u64_field(&resp2, "starting_replicas"),
        1,
        "body={resp2}"
    );
    assert_eq!(
        extract_u64_field(&resp2, "ready_replicas"),
        0,
        "body={resp2}"
    );
    assert_eq!(extract_u64_field(&resp2, "valid_for_ms"), 0, "body={resp2}");
    assert_eq!(h.log.list_jobs().len(), 1);

    // Once the replica reports ready, admission answers ready_replicas=1 and valid_for_ms=ADMISSION_VALID.
    h.place_and_ready(cold_job);
    let (st, warm_resp) = h.admit("cold-fn", &h.key_a, 1);
    assert_eq!(st, 200, "body={warm_resp}");
    assert_eq!(
        extract_u64_field(&warm_resp, "ready_replicas"),
        1,
        "body={warm_resp}"
    );
    assert_eq!(
        extract_u64_field(&warm_resp, "starting_replicas"),
        0,
        "body={warm_resp}"
    );
    assert_eq!(
        extract_u64_field(&warm_resp, "valid_for_ms"),
        ADMISSION_VALID,
        "body={warm_resp}"
    );
    assert_eq!(h.log.list_jobs().len(), 1);

    // 50 concurrent cold admissions against a fresh function still yield exactly one replica job.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"burst-fn","spec_digest":"{SPEC_HEX_B}","queue_object_id":502,"min_replicas":0,"max_replicas":8}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    let n_threads = 50usize;
    let barrier = Arc::new(Barrier::new(n_threads));
    let mut handles = Vec::with_capacity(n_threads);
    for _ in 0..n_threads {
        let bar = Arc::clone(&barrier);
        let key = h.key_a.clone();
        handles.push(thread::spawn(move || {
            bar.wait();
            send(
                addr,
                "POST",
                "/v1/functions/burst-fn/admissions",
                Some(&key),
                Some(r#"{"count":2}"#),
            )
        }));
    }
    for handle in handles {
        let (st, body) = handle.join().expect("admission thread panicked");
        assert_eq!(st, 200, "concurrent admission failed: {body}");
        assert_eq!(extract_u64_field(&body, "revision"), 1, "body={body}");
        assert_eq!(
            extract_u64_field(&body, "queue_object_id"),
            502,
            "body={body}"
        );
        assert_eq!(
            extract_u64_field(&body, "starting_replicas"),
            1,
            "body={body}"
        );
        assert_eq!(extract_u64_field(&body, "ready_replicas"), 0, "body={body}");
        assert_eq!(extract_u64_field(&body, "valid_for_ms"), 0, "body={body}");
    }

    // Exactly 1 new replica job on the log for burst-fn (2 total across cold-fn + burst-fn).
    let burst_jobs: Vec<JobId> = h
        .log
        .list_jobs()
        .into_iter()
        .filter(|j| {
            h.log
                .query_job(j.job_id)
                .create_request
                .is_some_and(|r| r.spec_digest == [0xBB; 32])
        })
        .map(|j| j.job_id)
        .collect();
    assert_eq!(
        burst_jobs.len(),
        1,
        "50 concurrent cold admissions must start exactly 1 replica"
    );

    let (st, status_body) = h.status("burst-fn", &h.key_a);
    assert_eq!(st, 200, "body={status_body}");
    let rev1 = status_revision_item(&status_body, 1);
    assert_eq!(extract_u64_field(rev1, "accepted"), 100);
    assert_eq!(extract_u64_field(rev1, "rejected"), 0);
    assert_eq!(extract_u64_field(rev1, "starting"), 1);
    assert_eq!(extract_u64_field(rev1, "ready"), 0);

    // Report burst-fn replica ready and verify warm admission returns ADMISSION_VALID.
    h.place_and_ready(burst_jobs[0]);
    let (st, warm) = h.admit("burst-fn", &h.key_a, 1);
    assert_eq!(st, 200, "body={warm}");
    assert_eq!(extract_u64_field(&warm, "ready_replicas"), 1, "body={warm}");
    assert_eq!(
        extract_u64_field(&warm, "starting_replicas"),
        0,
        "body={warm}"
    );
    assert_eq!(
        extract_u64_field(&warm, "valid_for_ms"),
        ADMISSION_VALID,
        "body={warm}"
    );
    assert_eq!(h.log.list_jobs().len(), 2);
}

#[test]
fn admission_hold_keeps_one_replica_extends_with_bound_and_expires() {
    let h = AdmissionHarness::start();
    let addr = h.api.local_addr();
    let hold_ms = u64::try_from(ADMISSION_HOLD.as_millis()).unwrap();

    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"hold-fn","spec_digest":"{SPEC_HEX_A}","queue_object_id":510,"min_replicas":0,"max_replicas":4}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    // Cold admission at T0 sets hold until T0 + hold_ms.
    h.set_now_ms(BASE_UNIX_MS);
    let (st, resp) = h.admit("hold-fn", &h.key_a, 1);
    assert_eq!(st, 200, "body={resp}");
    let rep1 = h.log.list_jobs()[0].job_id;
    h.place_and_ready(rep1);

    // Autoscaler posts desired=0 during hold -> held at 1 and response signals admission_held:true.
    h.set_now_ms(BASE_UNIX_MS + 10_000);
    let (st, scale_body) = h.scale_with_sample(1, "hold-fn", 1, 0, 0, BASE_UNIX_MS + 10_000);
    assert_eq!(st, 200, "body={scale_body}");
    assert_eq!(
        extract_u64_field(&scale_body, "desired"),
        1,
        "body={scale_body}"
    );
    assert_eq!(
        extract_u64_field(&scale_body, "ready"),
        1,
        "body={scale_body}"
    );
    assert!(
        scale_body.contains(r#""admission_held":true"#),
        "body={scale_body}"
    );
    assert!(h.worker.take_received().is_empty());

    // Hold never raises count above 1 on its own: scaling to 2 then back to 1 reports admission_held:false.
    let (st, scale_two) = h.scale_with_sample(1, "hold-fn", 1, 2, 4, BASE_UNIX_MS + 11_000);
    assert_eq!(st, 200, "body={scale_two}");
    assert_eq!(
        extract_u64_field(&scale_two, "desired"),
        2,
        "body={scale_two}"
    );
    assert!(
        scale_two.contains(r#""admission_held":false"#),
        "body={scale_two}"
    );
    let rep2 = h.log.list_jobs()[1].job_id;
    h.place_and_ready(rep2);

    let (st, scale_one) = h.scale_with_sample(1, "hold-fn", 1, 1, 1, BASE_UNIX_MS + 12_000);
    assert_eq!(st, 200, "body={scale_one}");
    assert_eq!(
        extract_u64_field(&scale_one, "desired"),
        1,
        "body={scale_one}"
    );
    assert!(
        scale_one.contains(r#""admission_held":false"#),
        "body={scale_one}"
    );
    for term in h.worker.take_received() {
        h.exit_job(term.job_id);
    }

    // Admission at T0 + 20s extends hold to T0 + 20s + hold_ms (NOT T0 + 2 * hold_ms).
    let t_second = BASE_UNIX_MS + 20_000;
    h.set_now_ms(t_second);
    let (st, _) = h.admit("hold-fn", &h.key_a, 1);
    assert_eq!(st, 200);

    // 1 ms before extended expiry: still held at 1.
    let t_before_expiry = t_second + hold_ms - 1;
    h.set_now_ms(t_before_expiry);
    let (st, held_again) = h.scale_with_sample(1, "hold-fn", 1, 0, 0, t_before_expiry);
    assert_eq!(st, 200, "body={held_again}");
    assert_eq!(
        extract_u64_field(&held_again, "desired"),
        1,
        "body={held_again}"
    );
    assert!(
        held_again.contains(r#""admission_held":true"#),
        "body={held_again}"
    );
    assert!(h.worker.take_received().is_empty());

    // At exact expiry (t_second + hold_ms): hold has expired, desired=0 stops the replica.
    let t_expiry = t_second + hold_ms;
    h.set_now_ms(t_expiry);
    let (st, stopped) = h.scale_with_sample(1, "hold-fn", 1, 0, 0, t_expiry);
    assert_eq!(st, 200, "body={stopped}");
    assert_eq!(extract_u64_field(&stopped, "desired"), 0, "body={stopped}");
    assert!(
        stopped.contains(r#""admission_held":false"#),
        "body={stopped}"
    );
    let terms = h.worker.take_received();
    assert_eq!(terms.len(), 1);
    assert_eq!(terms[0].job_id, rep1);
    h.exit_job(rep1);

    let (st, final_status) = h.status("hold-fn", &h.key_a);
    assert_eq!(st, 200, "body={final_status}");
    let rev1 = status_revision_item(&final_status, 1);
    assert_eq!(extract_u64_field(rev1, "ready"), 0);
    assert_eq!(extract_u64_field(rev1, "starting"), 0);
    assert_eq!(extract_u64_field(rev1, "stopping"), 0);
}

#[test]
fn cold_admission_refuses_max_replicas_zero_missing_spec_and_slot_exhaustion() {
    let h = AdmissionHarness::start();
    let addr = h.api.local_addr();

    // 1. max_replicas == 0: cold admission fails and counts nothing as accepted.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"zero-cap","spec_digest":"{SPEC_HEX_A}","queue_object_id":520,"min_replicas":0,"max_replicas":0}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    let (st, err) = h.admit("zero-cap", &h.key_a, 5);
    assert_eq!(st, 409, "expected 409 max_replicas_zero: {err}");
    assert!(err.contains("max_replicas_zero"), "body={err}");
    assert!(h.log.list_jobs().is_empty());

    let (st, st_body) = h.status("zero-cap", &h.key_a);
    assert_eq!(st, 200, "body={st_body}");
    let rev1 = status_revision_item(&st_body, 1);
    assert_eq!(extract_u64_field(rev1, "accepted"), 0);
    assert_eq!(extract_u64_field(rev1, "rejected"), 0);
    assert_eq!(extract_u64_field(rev1, "desired"), 0);

    // 2. Missing spec_digest: matches scale's 409 missing_spec_digest, nothing accepted.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(r#"{"name":"nospec-fn","image":"registry.local/fn:v1","queue_object_id":521}"#),
    );
    assert_eq!(st, 201, "body={body}");

    let (st, err) = h.admit("nospec-fn", &h.key_a, 3);
    assert_eq!(st, 409, "expected 409 missing_spec_digest: {err}");
    assert!(err.contains("missing_spec_digest"), "body={err}");
    assert!(h.log.list_jobs().is_empty());
    let (st, st_body) = h.status("nospec-fn", &h.key_a);
    assert_eq!(st, 200);
    assert_eq!(
        extract_u64_field(status_revision_item(&st_body, 1), "accepted"),
        0
    );

    // 3. Slot exhaustion (every create expires): returns scale's 503 replica_spawn_exhausted,
    //    leaves desired at 0, and counts nothing as accepted.
    let log2 = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let log_server = LogServer::bind("127.0.0.1:0", log2.clone()).expect("bind log server");
    let proxy = ExpireCreatesProxy::start(log_server.local_addr());

    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(1, "tenant-a", TenantQuotaMode::HomeShard))
        .unwrap();
    let key = tenants.issue_api_key(1, "k-a").unwrap().plaintext_key;

    let cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::RemoteLog(proxy.addr),
    )
    .with_api_key(Some(ADMIN_KEY.into()))
    .with_tenants(tenants);
    let api2 = ApiServer::start(cfg).expect("start api2");
    let addr2 = api2.local_addr();

    let (st, body) = send(
        addr2,
        "POST",
        "/v1/functions",
        Some(&key),
        Some(&format!(
            r#"{{"name":"slot-exhaust","spec_digest":"{SPEC_HEX_A}","queue_object_id":522}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    let (st, err) = send(
        addr2,
        "POST",
        "/v1/functions/slot-exhaust/admissions",
        Some(&key),
        Some(r#"{"count":4}"#),
    );
    assert_eq!(st, 503, "expected 503 replica_spawn_exhausted: {err}");
    assert!(err.contains("replica_spawn_exhausted"), "body={err}");
    assert_eq!(proxy.create_attempts.load(Ordering::Acquire), 9);
    assert!(log2.list_jobs().is_empty());

    let (st, st_body) = send(
        addr2,
        "GET",
        "/v1/functions/slot-exhaust/status",
        Some(&key),
        None,
    );
    assert_eq!(st, 200, "body={st_body}");
    let rev1 = status_revision_item(&st_body, 1);
    assert_eq!(extract_u64_field(rev1, "accepted"), 0);
    assert_eq!(extract_u64_field(rev1, "rejected"), 0);
    assert_eq!(extract_u64_field(rev1, "desired"), 0);
}

#[test]
fn status_reports_counters_per_revision_and_rollback_routes_admissions() {
    let h = AdmissionHarness::start();
    let addr = h.api.local_addr();

    // Create revision 1.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"rev-fn","spec_digest":"{SPEC_HEX_A}","queue_object_id":601}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    let (st, a1) = h.admit("rev-fn", &h.key_a, 4);
    assert_eq!(st, 200, "body={a1}");
    assert_eq!(extract_u64_field(&a1, "revision"), 1);
    assert_eq!(extract_u64_field(&a1, "queue_object_id"), 601);

    // Deploy revision 2.
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/rev-fn",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"spec_digest":"{SPEC_HEX_B}","queue_object_id":602}}"#
        )),
    );
    assert_eq!(st, 200, "body={body}");

    let (st, a2) = h.admit("rev-fn", &h.key_a, 7);
    assert_eq!(st, 200, "body={a2}");
    assert_eq!(extract_u64_field(&a2, "revision"), 2);
    assert_eq!(extract_u64_field(&a2, "queue_object_id"), 602);

    // Roll back to revision 1: new admissions go to rev 1; rev 2's counters stay intact.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions/rev-fn/rollback",
        Some(&h.key_a),
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 200, "body={body}");

    let (st, a3) = h.admit("rev-fn", &h.key_a, 5);
    assert_eq!(st, 200, "body={a3}");
    assert_eq!(extract_u64_field(&a3, "revision"), 1);
    assert_eq!(extract_u64_field(&a3, "queue_object_id"), 601);
    assert_eq!(extract_u64_field(&a3, "starting_replicas"), 1);

    // Only 2 replica jobs total (1 for rev 1, 1 for rev 2).
    assert_eq!(
        h.log
            .list_jobs()
            .into_iter()
            .filter(|j| j.state != JobState::Exited)
            .count(),
        2
    );

    let (st, st_body) = h.status("rev-fn", &h.key_a);
    assert_eq!(st, 200, "body={st_body}");
    let rev1 = status_revision_item(&st_body, 1);
    let rev2 = status_revision_item(&st_body, 2);
    assert_eq!(extract_u64_field(rev1, "accepted"), 9);
    assert_eq!(extract_u64_field(rev1, "rejected"), 0);
    assert_eq!(extract_u64_field(rev2, "accepted"), 7);
    assert_eq!(extract_u64_field(rev2, "rejected"), 0);
}

#[test]
fn admission_authorization_method_and_input_validation() {
    let h = AdmissionHarness::start();
    let addr = h.api.local_addr();

    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"auth-fn","spec_digest":"{SPEC_HEX_A}","queue_object_id":701}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    // Unauthenticated -> 401.
    let (st, _) = send(
        addr,
        "POST",
        "/v1/functions/auth-fn/admissions",
        None,
        Some(r#"{"count":1}"#),
    );
    assert_eq!(st, 401);

    // Cross-tenant -> 404 (zero existence oracle).
    let (st, _) = h.admit("auth-fn", &h.key_b, 1);
    assert_eq!(st, 404);

    // Unknown function -> 404.
    let (st, _) = h.admit("does-not-exist", &h.key_a, 1);
    assert_eq!(st, 404);

    // Non-POST method -> 405 with Allow: POST.
    let (st, hdrs, _) = send_raw(
        addr,
        "GET",
        "/v1/functions/auth-fn/admissions",
        Some(&h.key_a),
        None,
    );
    assert_eq!(st, 405);
    assert_eq!(header_value(&hdrs, "allow"), Some("POST"));

    // Invalid payloads -> 400.
    let over_bound = format!(r#"{{"count":{}}}"#, MAX_ADMISSION_COUNT + 1);
    for bad in [
        r#"{}"#,
        r#"{"count":0}"#,
        r#"{"count":-1}"#,
        r#"{"count":1.5}"#,
        r#"{"count":1.0}"#,
        r#"{"count":"1"}"#,
        r#"{"count":null}"#,
        r#"{"count":true}"#,
        over_bound.as_str(),
        r#"{"count":1,"unknown":true}"#,
        r#"[]"#,
        r#"not-json"#,
    ] {
        let (st, body) = send(
            addr,
            "POST",
            "/v1/functions/auth-fn/admissions",
            Some(&h.key_a),
            Some(bad),
        );
        assert_eq!(st, 400, "bad payload `{bad}` should be 400, got: {body}");
    }

    assert!(h.log.list_jobs().is_empty());
}

#[test]
fn max_queued_crud_and_validation() {
    let h = AdmissionHarness::start();
    let addr = h.api.local_addr();

    // Absent by default.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"mq-default","spec_digest":"{SPEC_HEX_A}","queue_object_id":801}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");
    assert!(!body.contains("max_queued"), "body={body}");

    // Invalid values on create -> 400.
    let over_cap = format!(
        r#"{{"name":"mq-bad","spec_digest":"{SPEC_HEX_A}","queue_object_id":802,"max_queued":{}}}"#,
        MAX_FUNCTION_MAX_QUEUED + 1
    );
    for bad in [
        format!(
            r#"{{"name":"mq-bad","spec_digest":"{SPEC_HEX_A}","queue_object_id":802,"max_queued":0}}"#
        ),
        format!(
            r#"{{"name":"mq-bad","spec_digest":"{SPEC_HEX_A}","queue_object_id":802,"max_queued":-5}}"#
        ),
        format!(
            r#"{{"name":"mq-bad","spec_digest":"{SPEC_HEX_A}","queue_object_id":802,"max_queued":"10"}}"#
        ),
        over_cap,
    ] {
        let (st, err) = send(addr, "POST", "/v1/functions", Some(&h.key_a), Some(&bad));
        assert_eq!(st, 400, "bad payload `{bad}` -> {err}");
    }

    // Valid create with max_queued, surfaced on GET and internal discovery.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"mq-capped","spec_digest":"{SPEC_HEX_A}","queue_object_id":803,"max_queued":25}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");
    assert_eq!(extract_u64_field(&body, "max_queued"), 25, "body={body}");

    let (st, got) = send(addr, "GET", "/v1/functions/mq-capped", Some(&h.key_a), None);
    assert_eq!(st, 200, "body={got}");
    assert_eq!(extract_u64_field(&got, "max_queued"), 25, "body={got}");

    let (st, internal) = send(addr, "GET", "/v1/internal/functions", Some(ADMIN_KEY), None);
    assert_eq!(st, 200, "body={internal}");
    assert!(internal.contains(r#""max_queued":25"#), "body={internal}");

    // Invalid values on PATCH -> 400.
    let over_patch = format!(r#"{{"max_queued":{}}}"#, MAX_FUNCTION_MAX_QUEUED + 1);
    for bad in [
        r#"{"max_queued":0}"#,
        r#"{"max_queued":-1}"#,
        r#"{"max_queued":"10"}"#,
        over_patch.as_str(),
    ] {
        let (st, err) = send(
            addr,
            "PATCH",
            "/v1/functions/mq-capped",
            Some(&h.key_a),
            Some(bad),
        );
        assert_eq!(st, 400, "bad patch `{bad}` -> {err}");
    }

    // PATCH updates max_queued in place without bumping revision, and null clears it.
    let (st, patched) = send(
        addr,
        "PATCH",
        "/v1/functions/mq-capped",
        Some(&h.key_a),
        Some(r#"{"max_queued":10}"#),
    );
    assert_eq!(st, 200, "body={patched}");
    assert_eq!(extract_u64_field(&patched, "revision"), 1);
    assert_eq!(extract_u64_field(&patched, "max_queued"), 10);

    let (st, cleared) = send(
        addr,
        "PATCH",
        "/v1/functions/mq-capped",
        Some(&h.key_a),
        Some(r#"{"max_queued":null}"#),
    );
    assert_eq!(st, 200, "body={cleared}");
    assert_eq!(extract_u64_field(&cleared, "revision"), 1);
    assert!(!cleared.contains("max_queued"), "body={cleared}");
}

#[test]
fn max_queued_enforces_429_counts_admitted_since_sample_skips_stale_and_resets_on_new_sample() {
    let h = AdmissionHarness::start();
    let addr = h.api.local_addr();
    let stale_ms = u64::try_from(ADMISSION_SAMPLE_STALE.as_millis()).unwrap();

    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"bp-fn","spec_digest":"{SPEC_HEX_A}","queue_object_id":810,"min_replicas":0,"max_replicas":4,"max_queued":10}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    // No sample yet: API will not guess, so admission succeeds even for count > max_queued.
    h.set_now_ms(BASE_UNIX_MS);
    let (st, a0) = h.admit("bp-fn", &h.key_a, 20);
    assert_eq!(st, 200, "body={a0}");
    let rep1 = h.log.list_jobs()[0].job_id;
    h.place_and_ready(rep1);

    // Post a fresh sample (queued=6) at T0.
    let (st, s0) = h.scale_with_sample(1, "bp-fn", 1, 1, 6, BASE_UNIX_MS);
    assert_eq!(st, 200, "body={s0}");

    // 6 + 5 = 11 > 10 -> 429 queue_full, counted in rejected.
    let (st, headers, full1) = send_raw(
        h.api.local_addr(),
        "POST",
        "/v1/functions/bp-fn/admissions",
        Some(&h.key_a),
        Some(r#"{"count":5}"#),
    );
    assert_eq!(st, 429, "body={full1}");
    assert_eq!(
        header_value(&headers, "Retry-After"),
        Some("1"),
        "{headers}"
    );
    assert!(full1.contains(r#""error":"queue_full""#), "body={full1}");
    assert_eq!(extract_u64_field(&full1, "queued"), 6, "body={full1}");
    assert_eq!(extract_u64_field(&full1, "max_queued"), 10, "body={full1}");

    // 6 + 4 = 10 <= 10 -> admitted; admitted_since_sample becomes 4 (estimated depth 10).
    let (st, ok1) = h.admit("bp-fn", &h.key_a, 4);
    assert_eq!(st, 200, "body={ok1}");

    // Next admission includes admitted_since_sample: 10 + 1 = 11 > 10 -> 429 queue_full.
    let (st, full2) = h.admit("bp-fn", &h.key_a, 1);
    assert_eq!(st, 429, "body={full2}");
    assert!(full2.contains(r#""error":"queue_full""#), "body={full2}");
    assert_eq!(extract_u64_field(&full2, "queued"), 10, "body={full2}");
    assert_eq!(extract_u64_field(&full2, "max_queued"), 10, "body={full2}");

    // 1 ms before staleness bound: still refused on depth.
    h.set_now_ms(BASE_UNIX_MS + stale_ms - 1);
    let (st, full3) = h.admit("bp-fn", &h.key_a, 1);
    assert_eq!(st, 429, "body={full3}");
    assert_eq!(extract_u64_field(&full3, "queued"), 10, "body={full3}");

    // At staleness bound: sample is stale, nothing is refused on depth.
    let t1 = BASE_UNIX_MS + stale_ms;
    h.set_now_ms(t1);
    let (st, ok_stale) = h.admit("bp-fn", &h.key_a, 50);
    assert_eq!(st, 200, "body={ok_stale}");

    // New sample at T1 resets admitted_since_sample to 0 (queued=3).
    let (st, s1) = h.scale_with_sample(1, "bp-fn", 1, 1, 3, t1);
    assert_eq!(st, 200, "body={s1}");

    // 3 + 7 = 10 <= 10 -> accepted.
    let (st, ok2) = h.admit("bp-fn", &h.key_a, 7);
    assert_eq!(st, 200, "body={ok2}");

    // 10 + 1 = 11 > 10 -> 429 queue_full.
    let (st, full4) = h.admit("bp-fn", &h.key_a, 1);
    assert_eq!(st, 429, "body={full4}");
    assert_eq!(extract_u64_field(&full4, "queued"), 10, "body={full4}");
    assert_eq!(extract_u64_field(&full4, "max_queued"), 10, "body={full4}");

    // Verify per-revision accepted and rejected totals in status, and that rolling to rev 2
    // and back to rev 1 preserves both accepted and rejected per revision.
    // accepted: 20 + 4 + 50 + 7 = 81; rejected: 5 + 1 + 1 + 1 = 8.
    let (st, st_body) = h.status("bp-fn", &h.key_a);
    assert_eq!(st, 200, "body={st_body}");
    let rev1 = status_revision_item(&st_body, 1);
    assert_eq!(extract_u64_field(rev1, "accepted"), 81, "body={st_body}");
    assert_eq!(extract_u64_field(rev1, "rejected"), 8, "body={st_body}");

    let (st, patch_body) = send(
        addr,
        "PATCH",
        "/v1/functions/bp-fn",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"spec_digest":"{SPEC_HEX_B}","queue_object_id":812}}"#
        )),
    );
    assert_eq!(st, 200, "body={patch_body}");
    let (st, s2) = h.scale_with_sample(1, "bp-fn", 2, 0, 10, t1);
    assert_eq!(st, 200, "body={s2}");
    let (st, rev2_full) = h.admit("bp-fn", &h.key_a, 2);
    assert_eq!(st, 429, "body={rev2_full}");

    let (st, rb_body) = send(
        addr,
        "POST",
        "/v1/functions/bp-fn/rollback",
        Some(&h.key_a),
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 200, "body={rb_body}");

    let (st, st_after_rb) = h.status("bp-fn", &h.key_a);
    assert_eq!(st, 200, "body={st_after_rb}");
    let rev1 = status_revision_item(&st_after_rb, 1);
    let rev2 = status_revision_item(&st_after_rb, 2);
    assert_eq!(
        extract_u64_field(rev1, "accepted"),
        81,
        "body={st_after_rb}"
    );
    assert_eq!(extract_u64_field(rev1, "rejected"), 8, "body={st_after_rb}");
    assert_eq!(extract_u64_field(rev2, "accepted"), 0, "body={st_after_rb}");
    assert_eq!(extract_u64_field(rev2, "rejected"), 2, "body={st_after_rb}");

    // Cold pool with a fresh full sample refuses with 429 without spawning a replica.
    let jobs_before = h.log.list_jobs().len();
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"bp-cold","spec_digest":"{SPEC_HEX_A}","queue_object_id":811,"min_replicas":0,"max_replicas":2,"max_queued":5}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");
    let (st, sc) = h.scale_with_sample(1, "bp-cold", 1, 0, 5, t1);
    assert_eq!(st, 200, "body={sc}");

    let (st, cold_full) = h.admit("bp-cold", &h.key_a, 1);
    assert_eq!(st, 429, "body={cold_full}");
    assert!(
        cold_full.contains(r#""error":"queue_full""#),
        "body={cold_full}"
    );
    assert_eq!(extract_u64_field(&cold_full, "queued"), 5);
    assert_eq!(extract_u64_field(&cold_full, "max_queued"), 5);
    assert_eq!(h.log.list_jobs().len(), jobs_before);

    let (st, cold_status) = h.status("bp-cold", &h.key_a);
    assert_eq!(st, 200, "body={cold_status}");
    let cold_rev1 = status_revision_item(&cold_status, 1);
    assert_eq!(extract_u64_field(cold_rev1, "accepted"), 0);
    assert_eq!(extract_u64_field(cold_rev1, "rejected"), 1);
}

#[test]
fn admission_hold_applies_to_current_revision_only() {
    let h = AdmissionHarness::start();
    let addr = h.api.local_addr();
    let spec_c = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    // Case 1: admit on rev 2, roll back to rev 1, let rev 2's replica exit, scale(rev 2, desired 0).
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"hold-rev-rb","spec_digest":"{SPEC_HEX_A}","queue_object_id":901,"min_replicas":0,"max_replicas":4}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/hold-rev-rb",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"spec_digest":"{SPEC_HEX_B}","queue_object_id":902}}"#
        )),
    );
    assert_eq!(st, 200, "body={body}");

    h.set_now_ms(BASE_UNIX_MS);
    let (st, admit_body) = h.admit("hold-rev-rb", &h.key_a, 1);
    assert_eq!(st, 200, "body={admit_body}");
    assert_eq!(extract_u64_field(&admit_body, "revision"), 2);
    let jobs_before = h.log.list_jobs();
    assert_eq!(jobs_before.len(), 1);
    let rev2_job = jobs_before[0].job_id;
    h.place_and_ready(rev2_job);

    let (st, rb_body) = send(
        addr,
        "POST",
        "/v1/functions/hold-rev-rb/rollback",
        Some(&h.key_a),
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 200, "body={rb_body}");

    h.exit_job(rev2_job);

    h.set_now_ms(BASE_UNIX_MS + 5_000);
    let (st, scale_body) = h.scale_with_sample(1, "hold-rev-rb", 2, 0, 0, BASE_UNIX_MS + 5_000);
    assert_eq!(st, 200, "body={scale_body}");
    assert_eq!(
        extract_u64_field(&scale_body, "desired"),
        0,
        "non-current rev 2 after rollback must not be held: {scale_body}"
    );
    assert_eq!(extract_u64_field(&scale_body, "starting"), 0);
    assert_eq!(extract_u64_field(&scale_body, "ready"), 0);
    assert!(
        scale_body.contains(r#""admission_held":false"#),
        "body={scale_body}"
    );
    assert_eq!(
        h.log.list_jobs().len(),
        1,
        "no new replica may be started for non-current rev 2 after rollback"
    );

    // Case 2: admit on rev 2, deploy rev 3 over rev 2, let rev 2's replica exit, scale(rev 2, desired 0).
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"hold-rev-deploy","spec_digest":"{SPEC_HEX_A}","queue_object_id":911,"min_replicas":0,"max_replicas":4}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/hold-rev-deploy",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"spec_digest":"{SPEC_HEX_B}","queue_object_id":912}}"#
        )),
    );
    assert_eq!(st, 200, "body={body}");

    h.set_now_ms(BASE_UNIX_MS);
    let (st, admit_body) = h.admit("hold-rev-deploy", &h.key_a, 1);
    assert_eq!(st, 200, "body={admit_body}");
    assert_eq!(extract_u64_field(&admit_body, "revision"), 2);
    let jobs_after_admit = h.log.list_jobs();
    assert_eq!(jobs_after_admit.len(), 2);
    let rev2_deploy_job = jobs_after_admit
        .iter()
        .find(|j| j.job_id != rev2_job)
        .unwrap()
        .job_id;
    h.place_and_ready(rev2_deploy_job);

    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/hold-rev-deploy",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"spec_digest":"{spec_c}","queue_object_id":913}}"#
        )),
    );
    assert_eq!(st, 200, "body={body}");
    assert_eq!(extract_u64_field(&body, "revision"), 3);

    h.exit_job(rev2_deploy_job);

    h.set_now_ms(BASE_UNIX_MS + 5_000);
    let (st, scale_body) = h.scale_with_sample(1, "hold-rev-deploy", 2, 0, 0, BASE_UNIX_MS + 5_000);
    assert_eq!(st, 200, "body={scale_body}");
    assert_eq!(
        extract_u64_field(&scale_body, "desired"),
        0,
        "non-current rev 2 after deploying rev 3 must not be held: {scale_body}"
    );
    assert_eq!(extract_u64_field(&scale_body, "starting"), 0);
    assert_eq!(extract_u64_field(&scale_body, "ready"), 0);
    assert!(
        scale_body.contains(r#""admission_held":false"#),
        "body={scale_body}"
    );
    assert_eq!(
        h.log.list_jobs().len(),
        2,
        "no new replica may be started for non-current rev 2 after deploying rev 3"
    );
}

#[test]
fn queue_sample_staleness_uses_api_receipt_clock() {
    let h = AdmissionHarness::start();
    let addr = h.api.local_addr();
    let stale_ms = u64::try_from(ADMISSION_SAMPLE_STALE.as_millis()).unwrap();

    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"clock-skew-fn","spec_digest":"{SPEC_HEX_A}","queue_object_id":921,"min_replicas":0,"max_replicas":4,"max_queued":5}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    // Warm up one ready replica.
    let t0 = BASE_UNIX_MS;
    h.set_now_ms(t0);
    let (st, _) = h.admit("clock-skew-fn", &h.key_a, 1);
    assert_eq!(st, 200);
    let rep = h.log.list_jobs()[0].job_id;
    h.place_and_ready(rep);

    // 1. Sample whose `sampled_at_unix_ms` is far in the future (+1 hour):
    //    status still shows the autoscaler's timestamp, and staleness expires 15 s after receipt.
    let future_sampled_at = t0 + 3_600_000;
    let (st, sc) = h.scale_with_sample(1, "clock-skew-fn", 1, 1, 5, future_sampled_at);
    assert_eq!(st, 200, "body={sc}");

    let (st, st_body) = h.status("clock-skew-fn", &h.key_a);
    assert_eq!(st, 200, "body={st_body}");
    assert_eq!(
        extract_u64_field(status_revision_item(&st_body, 1), "sampled_at_unix_ms"),
        future_sampled_at,
        "status must report autoscaler's sampled_at_unix_ms verbatim"
    );

    h.set_now_ms(t0 + stale_ms - 1);
    let (st, full) = h.admit("clock-skew-fn", &h.key_a, 1);
    assert_eq!(st, 429, "sample should still be fresh before 15s: {full}");

    h.set_now_ms(t0 + stale_ms);
    let (st, ok_stale) = h.admit("clock-skew-fn", &h.key_a, 1);
    assert_eq!(
        st, 200,
        "future-stamped sample must be stale 15s after API receipt: {ok_stale}"
    );

    // 2. Sample whose `sampled_at_unix_ms` is an hour old, but received just now:
    //    status shows the hour-old timestamp, and the sample is fresh for 15 s after receipt.
    let t1 = t0 + 60_000;
    let past_sampled_at = t1 - 3_600_000;
    h.set_now_ms(t1);
    let (st, sc) = h.scale_with_sample(1, "clock-skew-fn", 1, 1, 5, past_sampled_at);
    assert_eq!(st, 200, "body={sc}");

    let (st, st_body) = h.status("clock-skew-fn", &h.key_a);
    assert_eq!(st, 200, "body={st_body}");
    assert_eq!(
        extract_u64_field(status_revision_item(&st_body, 1), "sampled_at_unix_ms"),
        past_sampled_at,
        "status must still report autoscaler's hour-old sampled_at_unix_ms"
    );

    let (st, full_now) = h.admit("clock-skew-fn", &h.key_a, 1);
    assert_eq!(
        st, 429,
        "hour-old sample received just now must be fresh: {full_now}"
    );

    h.set_now_ms(t1 + stale_ms - 1);
    let (st, full_edge) = h.admit("clock-skew-fn", &h.key_a, 1);
    assert_eq!(st, 429, "body={full_edge}");

    h.set_now_ms(t1 + stale_ms);
    let (st, ok_after) = h.admit("clock-skew-fn", &h.key_a, 1);
    assert_eq!(st, 200, "body={ok_after}");
}

#[test]
fn admission_hold_bounded_when_clock_steps_backwards() {
    let h = AdmissionHarness::start();
    let addr = h.api.local_addr();
    let hold_ms = u64::try_from(ADMISSION_HOLD.as_millis()).unwrap();

    // Case A: scale observes a backward clock step and bounds the stored hold to now + hold_ms.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"backstep-scale","spec_digest":"{SPEC_HEX_A}","queue_object_id":931,"min_replicas":0,"max_replicas":4}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    let t0 = BASE_UNIX_MS;
    h.set_now_ms(t0);
    let (st, _) = h.admit("backstep-scale", &h.key_a, 1);
    assert_eq!(st, 200);
    let rep_a = h.log.list_jobs()[0].job_id;
    h.place_and_ready(rep_a);

    // Step wall clock backwards by 120 s (far larger than ADMISSION_HOLD = 30 s).
    let t1 = t0 - 120_000;
    h.set_now_ms(t1);
    let (st, sc1) = h.scale_with_sample(1, "backstep-scale", 1, 0, 0, t1);
    assert_eq!(st, 200, "body={sc1}");
    assert_eq!(extract_u64_field(&sc1, "desired"), 1, "body={sc1}");
    assert!(sc1.contains(r#""admission_held":true"#), "body={sc1}");

    // 1 ms before t1 + hold_ms: still held.
    h.set_now_ms(t1 + hold_ms - 1);
    let (st, sc2) = h.scale_with_sample(1, "backstep-scale", 1, 0, 0, t1 + hold_ms - 1);
    assert_eq!(st, 200, "body={sc2}");
    assert_eq!(extract_u64_field(&sc2, "desired"), 1, "body={sc2}");
    assert!(sc2.contains(r#""admission_held":true"#), "body={sc2}");

    // At t1 + hold_ms (still 90 s before t0): hold must have expired, NOT extended to t0 + hold_ms.
    h.set_now_ms(t1 + hold_ms);
    let (st, sc3) = h.scale_with_sample(1, "backstep-scale", 1, 0, 0, t1 + hold_ms);
    assert_eq!(st, 200, "body={sc3}");
    assert_eq!(
        extract_u64_field(&sc3, "desired"),
        0,
        "backward clock step must not extend hold past ADMISSION_HOLD: {sc3}"
    );
    assert!(sc3.contains(r#""admission_held":false"#), "body={sc3}");
    let terms = h.worker.take_received();
    assert_eq!(terms.len(), 1);
    assert_eq!(terms[0].job_id, rep_a);
    h.exit_job(rep_a);

    // Case B: admission after a backward clock step also clamps the stored hold to now + hold_ms.
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&h.key_a),
        Some(&format!(
            r#"{{"name":"backstep-admit","spec_digest":"{SPEC_HEX_B}","queue_object_id":932,"min_replicas":0,"max_replicas":4}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    h.set_now_ms(t0);
    let (st, _) = h.admit("backstep-admit", &h.key_a, 1);
    assert_eq!(st, 200);
    let rep_b = h
        .log
        .list_jobs()
        .into_iter()
        .find(|j| j.job_id != rep_a)
        .unwrap()
        .job_id;
    h.place_and_ready(rep_b);

    h.set_now_ms(t1);
    let (st, _) = h.admit("backstep-admit", &h.key_a, 1);
    assert_eq!(st, 200);

    h.set_now_ms(t1 + hold_ms - 1);
    let (st, sc_b1) = h.scale_with_sample(1, "backstep-admit", 1, 0, 0, t1 + hold_ms - 1);
    assert_eq!(st, 200, "body={sc_b1}");
    assert_eq!(extract_u64_field(&sc_b1, "desired"), 1, "body={sc_b1}");
    assert!(sc_b1.contains(r#""admission_held":true"#), "body={sc_b1}");

    h.set_now_ms(t1 + hold_ms);
    let (st, sc_b2) = h.scale_with_sample(1, "backstep-admit", 1, 0, 0, t1 + hold_ms);
    assert_eq!(st, 200, "body={sc_b2}");
    assert_eq!(
        extract_u64_field(&sc_b2, "desired"),
        0,
        "admission after backward clock step must not extend hold past ADMISSION_HOLD: {sc_b2}"
    );
    assert!(sc_b2.contains(r#""admission_held":false"#), "body={sc_b2}");
    let terms_b = h.worker.take_received();
    assert_eq!(terms_b.len(), 1);
    assert_eq!(terms_b[0].job_id, rep_b);
}

#[test]
fn rollback_slot_exhaustion_leaves_desired_replicas_unchanged() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let log_server = LogServer::bind("127.0.0.1:0", log.clone()).expect("bind log server");
    let proxy = ExpireCreatesProxy::start(log_server.local_addr());

    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(1, "tenant-a", TenantQuotaMode::HomeShard))
        .unwrap();
    let key = tenants.issue_api_key(1, "k-a").unwrap().plaintext_key;

    let cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::RemoteLog(proxy.addr),
    )
    .with_api_key(Some(ADMIN_KEY.into()))
    .with_tenants(tenants);
    let api = ApiServer::start(cfg).expect("start api");
    let addr = api.local_addr();

    // Create rev 1 with min_replicas = 0 (desired_replicas = 0).
    let (st, body) = send(
        addr,
        "POST",
        "/v1/functions",
        Some(&key),
        Some(&format!(
            r#"{{"name":"rb-exhaust","spec_digest":"{SPEC_HEX_A}","queue_object_id":941,"min_replicas":0,"max_replicas":4}}"#
        )),
    );
    assert_eq!(st, 201, "body={body}");

    // Deploy rev 2 and raise min_replicas to 2; rev 1 remains at desired_replicas = 0.
    let (st, body) = send(
        addr,
        "PATCH",
        "/v1/functions/rb-exhaust",
        Some(&key),
        Some(&format!(
            r#"{{"spec_digest":"{SPEC_HEX_B}","queue_object_id":942,"min_replicas":2}}"#
        )),
    );
    assert_eq!(st, 200, "body={body}");
    assert_eq!(extract_u64_field(&body, "revision"), 2);

    // Roll back to rev 1 while every replica create expires -> 503 replica_spawn_exhausted.
    let (st, rb_err) = send(
        addr,
        "POST",
        "/v1/functions/rb-exhaust/rollback",
        Some(&key),
        Some(r#"{"revision":1}"#),
    );
    assert_eq!(st, 503, "expected 503 replica_spawn_exhausted: {rb_err}");
    assert!(rb_err.contains("replica_spawn_exhausted"), "body={rb_err}");
    assert!(log.list_jobs().is_empty());

    // Current revision stays 2 and rev 1's desired_replicas remains 0 (where it was before rollback).
    let (st, fn_body) = send(addr, "GET", "/v1/functions/rb-exhaust", Some(&key), None);
    assert_eq!(st, 200, "body={fn_body}");
    assert_eq!(extract_u64_field(&fn_body, "revision"), 2);

    let (st, st_body) = send(
        addr,
        "GET",
        "/v1/functions/rb-exhaust/status",
        Some(&key),
        None,
    );
    assert_eq!(st, 200, "body={st_body}");
    let rev1 = status_revision_item(&st_body, 1);
    assert_eq!(
        extract_u64_field(rev1, "desired"),
        0,
        "failed rollback whose spawn skips every slot must leave desired_replicas unchanged: {st_body}"
    );
}
