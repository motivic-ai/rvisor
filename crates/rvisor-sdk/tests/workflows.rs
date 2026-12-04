#![forbid(unsafe_code)]

//! Unit, mock-HTTP, and live (`rvisor-infra-api`) integration tests for `/v1/workflows` CRUD,
//! durable step-state runs, tenant isolation, and `/internal/v1/workflows` admin discovery.

mod common;
use common::parse_json;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use rvisor_sdk::{
    AdminClient, ClaimWorkflowRunnerRequest, Client, ClientConfig, CreateTenantRequest,
    CreateWorkflowRequest, DeleteWorkflowResponse, Error, JobId, JobRuntime, JobTier,
    MAX_DESCRIPTION_LEN, MAX_ENTRY_FUNCTION_LEN, MAX_IDEMPOTENCY_KEY_LEN, MAX_RUN_ID_LEN,
    MAX_STEP_ERROR_LEN, MAX_STEP_KEY_LEN, MAX_WORKFLOW_NAME_LEN, MAX_WORKFLOW_RETRIES,
    MAX_WORKFLOW_TIMEOUT_MS, PatchWorkflowRequest, RecordWorkflowStepRequest,
    StartWorkflowRunRequest, WorkflowDefinition, WorkflowListResponse, WorkflowRun,
    WorkflowRunListResponse, WorkflowRunStatus, WorkflowStepCheckpointResponse, WorkflowStepRecord,
    WorkflowStepStatus, job_runtime_str, parse_job_runtime, validate_description,
    validate_entry_function, validate_idempotency_key, validate_output_digest, validate_run_id,
    validate_step_error, validate_step_key, validate_workflow_name, validate_workflow_retries,
    validate_workflow_timeout_ms,
};

// ---------------------------------------------------------------------------
// Minimal mock HTTP server
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct CapturedRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

type MockHandler =
    Arc<dyn Fn(&CapturedRequest) -> (u16, &'static str, String) + Send + Sync + 'static>;

struct MockServer {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&CapturedRequest) -> (u16, &'static str, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&shutdown);
        let captured = Arc::new(Mutex::new(Vec::new()));
        let cap_clone = Arc::clone(&captured);
        let handler: MockHandler = Arc::new(handler);

        let handle = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = incoming else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let target = parts.next().unwrap_or("").to_owned();
                let mut content_len = 0usize;
                let mut headers = Vec::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        let k = k.trim().to_owned();
                        let v = v.trim().to_owned();
                        if k.eq_ignore_ascii_case("content-length") {
                            content_len = v.parse().unwrap_or(0);
                        }
                        headers.push((k, v));
                    }
                }
                let mut body_bytes = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body_bytes);
                }
                let req = CapturedRequest {
                    method,
                    target,
                    headers,
                    body: String::from_utf8_lossy(&body_bytes).into_owned(),
                };
                cap_clone.lock().unwrap().push(req.clone());
                let (status, reason, resp_body) = handler(&req);
                let raw = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(raw.as_bytes());
            }
        });

        Self {
            addr,
            shutdown,
            captured,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn requests(&self) -> Vec<CapturedRequest> {
        self.captured.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[test]
fn validators_match_server_bounds_and_reject_path_traversal() {
    assert!(validate_workflow_name("a").is_ok());
    assert!(validate_workflow_name(&"a".repeat(MAX_WORKFLOW_NAME_LEN)).is_ok());
    assert!(validate_workflow_name("").is_err());
    assert!(validate_workflow_name(&"a".repeat(MAX_WORKFLOW_NAME_LEN + 1)).is_err());
    assert!(validate_workflow_name("-bad").is_err());
    assert!(validate_workflow_name("bad-").is_err());
    assert!(validate_workflow_name("BadCase").is_err());
    assert!(validate_workflow_name("has_under").is_err());
    assert!(validate_workflow_name("../escape").is_err());

    assert!(validate_step_key("step.1:init_ok-2").is_ok());
    assert!(validate_step_key(&"k".repeat(MAX_STEP_KEY_LEN)).is_ok());
    assert!(validate_step_key("").is_err());
    assert!(validate_step_key(&"k".repeat(MAX_STEP_KEY_LEN + 1)).is_err());
    assert!(validate_step_key(".").is_err());
    assert!(validate_step_key("..").is_err());
    assert!(validate_step_key("bad/slash").is_err());
    assert!(validate_step_key("bad?query").is_err());

    assert!(validate_run_id("wfr-0000000000000001").is_ok());
    assert!(validate_run_id(&"r".repeat(MAX_RUN_ID_LEN)).is_ok());
    assert!(validate_run_id("").is_err());
    assert!(validate_run_id(&"r".repeat(MAX_RUN_ID_LEN + 1)).is_err());
    assert!(validate_run_id(".").is_err());
    assert!(validate_run_id("..").is_err());
    assert!(validate_run_id("bad/slash").is_err());

    assert!(validate_idempotency_key("idem-key-123").is_ok());
    assert!(validate_idempotency_key(&"i".repeat(MAX_IDEMPOTENCY_KEY_LEN)).is_ok());
    assert!(validate_idempotency_key("").is_err());
    assert!(validate_idempotency_key(&"i".repeat(MAX_IDEMPOTENCY_KEY_LEN + 1)).is_err());
    assert!(validate_idempotency_key("has space").is_err());
    assert!(validate_idempotency_key("bad\r\n").is_err());

    assert!(validate_entry_function("fn.entry:v1_a-b").is_ok());
    assert!(validate_entry_function(&"f".repeat(MAX_ENTRY_FUNCTION_LEN)).is_ok());
    assert!(validate_entry_function("").is_err());
    assert!(validate_entry_function(&"f".repeat(MAX_ENTRY_FUNCTION_LEN + 1)).is_err());

    assert!(validate_description(&"d".repeat(MAX_DESCRIPTION_LEN)).is_ok());
    assert!(validate_description(&"d".repeat(MAX_DESCRIPTION_LEN + 1)).is_err());

    assert!(validate_step_error(&"e".repeat(MAX_STEP_ERROR_LEN)).is_ok());
    assert!(validate_step_error(&"e".repeat(MAX_STEP_ERROR_LEN + 1)).is_err());

    assert!(validate_output_digest(&"a".repeat(64)).is_ok());
    assert!(validate_output_digest(&"A".repeat(64)).is_ok());
    assert!(validate_output_digest(&"a".repeat(63)).is_err());
    assert!(validate_output_digest(&"g".repeat(64)).is_err());

    assert!(validate_workflow_retries(0).is_ok());
    assert!(validate_workflow_retries(MAX_WORKFLOW_RETRIES).is_ok());
    assert!(validate_workflow_retries(MAX_WORKFLOW_RETRIES + 1).is_err());

    assert!(validate_workflow_timeout_ms(1).is_ok());
    assert!(validate_workflow_timeout_ms(MAX_WORKFLOW_TIMEOUT_MS).is_ok());
    assert!(validate_workflow_timeout_ms(0).is_err());
    assert!(validate_workflow_timeout_ms(MAX_WORKFLOW_TIMEOUT_MS + 1).is_err());
}

#[test]
fn enums_patch_null_clearing_and_json_roundtrip() {
    for st in [
        WorkflowRunStatus::Running,
        WorkflowRunStatus::Succeeded,
        WorkflowRunStatus::Failed,
        WorkflowRunStatus::Cancelled,
    ] {
        assert_eq!(st.as_str().parse::<WorkflowRunStatus>().unwrap(), st);
        assert_eq!(st.to_string(), st.as_str());
    }
    assert!(!WorkflowRunStatus::Running.is_terminal());
    assert!(WorkflowRunStatus::Succeeded.is_terminal());
    assert!(WorkflowRunStatus::Failed.is_terminal());
    assert!(WorkflowRunStatus::Cancelled.is_terminal());
    assert!("bogus".parse::<WorkflowRunStatus>().is_err());

    for st in [
        WorkflowStepStatus::Pending,
        WorkflowStepStatus::Running,
        WorkflowStepStatus::Succeeded,
        WorkflowStepStatus::Failed,
    ] {
        assert_eq!(st.as_str().parse::<WorkflowStepStatus>().unwrap(), st);
        assert_eq!(st.to_string(), st.as_str());
    }
    assert!("bogus".parse::<WorkflowStepStatus>().is_err());

    for rt in [JobRuntime::Rvisor, JobRuntime::Bare] {
        assert_eq!(parse_job_runtime(job_runtime_str(rt)).unwrap(), rt);
    }
    assert!(parse_job_runtime("kvm").is_err());

    // PatchWorkflowRequest: omitted vs explicit null vs string
    let patch = PatchWorkflowRequest::new()
        .description("new desc")
        .clear_entry_function()
        .enabled(false)
        .tier(JobTier::Batch);
    let val = parse_json(&patch.to_json_string().unwrap()).unwrap();
    let obj = val.as_object().unwrap();
    assert_eq!(
        obj.get("description").and_then(|v| v.as_str()),
        Some("new desc")
    );
    assert!(obj.get("entry_function").is_some_and(|v| v.is_null()));
    assert!(!obj.contains_key("steps"));
    assert_eq!(obj.get("enabled").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(obj.get("tier").and_then(|v| v.as_str()), Some("batch"));

    // tenant_id=0 rejected client-side
    assert!(matches!(
        CreateWorkflowRequest::new("ok")
            .tenant_id(0)
            .to_json_string(),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        PatchWorkflowRequest::new().tenant_id(0).to_json_string(),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        StartWorkflowRunRequest::new().tenant_id(0).to_json_string(),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        RecordWorkflowStepRequest::new(WorkflowStepStatus::Running)
            .attempt(0)
            .to_json_string(),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        RecordWorkflowStepRequest::new(WorkflowStepStatus::Running)
            .complete_run(WorkflowRunStatus::Cancelled)
            .to_json_string(),
        Err(Error::InvalidInput(_))
    ));
    let runner_job = JobId::new(1, 42);
    let step_job = JobId::new(1, 99);
    assert!(matches!(
        ClaimWorkflowRunnerRequest::new(runner_job, 0).to_json_string(),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        ClaimWorkflowRunnerRequest::new(runner_job, 1)
            .tenant_id(0)
            .to_json_string(),
        Err(Error::InvalidInput(_))
    ));
    let claim_str = ClaimWorkflowRunnerRequest::new(runner_job, 2)
        .tenant_id(10)
        .to_json_string()
        .unwrap();
    let claim_val = parse_json(&claim_str).unwrap();
    let claim_obj = claim_val.as_object().unwrap();
    assert_eq!(
        claim_obj.get("job_id").and_then(|v| v.as_str()),
        Some(runner_job.to_string().as_str())
    );
    assert_eq!(claim_obj.get("attempt").and_then(|v| v.as_u64()), Some(2));
    assert_eq!(
        claim_obj.get("tenant_id").and_then(|v| v.as_u64()),
        Some(10)
    );

    let step_req_str = RecordWorkflowStepRequest::new(WorkflowStepStatus::Running)
        .attempt(1)
        .job_id(step_job)
        .to_json_string()
        .unwrap();
    let step_req_val = parse_json(&step_req_str).unwrap();
    assert_eq!(
        step_req_val
            .as_object()
            .unwrap()
            .get("job_id")
            .and_then(|v| v.as_str()),
        Some(step_job.to_string().as_str())
    );

    // Response JSON round-trips
    let def = WorkflowDefinition {
        id: "wf-000000000000000000000001".into(),
        tenant_id: 10,
        name: "etl".into(),
        generation: 1,
        description: Some("daily".into()),
        entry_function: Some("etl-fn".into()),
        steps: vec!["extract".into(), "load".into()],
        max_retries: 3,
        timeout_ms: 60_000,
        enabled: true,
        tier: JobTier::Spot,
        runtime: JobRuntime::Rvisor,
        created_at_unix_ms: 1000,
        updated_at_unix_ms: 1001,
    };
    assert_eq!(
        WorkflowDefinition::from_json_str(&def.to_json_string()).unwrap(),
        def
    );

    let list = WorkflowListResponse {
        workflows: vec![def],
        count: 1,
    };
    assert_eq!(
        WorkflowListResponse::from_json_str(&list.to_json_string()).unwrap(),
        list
    );

    let del = DeleteWorkflowResponse {
        deleted: true,
        id: "wf-000000000000000000000001".into(),
    };
    assert_eq!(
        DeleteWorkflowResponse::from_json_str(&del.to_json_string()).unwrap(),
        del
    );

    let step = WorkflowStepRecord {
        step_key: "extract".into(),
        attempt: 1,
        status: WorkflowStepStatus::Succeeded,
        output_digest: Some("ab".repeat(32)),
        error: None,
        job_id: Some(step_job),
        updated_at_unix_ms: 1005,
    };
    assert_eq!(
        WorkflowStepRecord::from_json_str(&step.to_json_string()).unwrap(),
        step
    );

    let step_no_job = WorkflowStepRecord {
        job_id: None,
        ..step.clone()
    };
    let step_no_job_json = parse_json(&step_no_job.to_json_string()).unwrap();
    assert!(!step_no_job_json.as_object().unwrap().contains_key("job_id"));
    assert_eq!(
        WorkflowStepRecord::from_json_str(&step_no_job_json.to_json_string()).unwrap(),
        step_no_job
    );

    let run = WorkflowRun {
        run_id: "wfr-0000000000000001".into(),
        tenant_id: 10,
        workflow_name: "etl".into(),
        workflow_generation: 1,
        status: WorkflowRunStatus::Succeeded,
        idempotency_key: Some("idem-1".into()),
        created_at_unix_ms: 1000,
        updated_at_unix_ms: 1010,
        completed_at_unix_ms: Some(1010),
        runner_job_id: Some(runner_job),
        runner_attempt: 2,
        steps: vec![step.clone()],
    };
    assert_eq!(
        WorkflowRun::from_json_str(&run.to_json_string()).unwrap(),
        run
    );

    let unclaimed_run = WorkflowRun {
        runner_job_id: None,
        runner_attempt: 0,
        ..run.clone()
    };
    let unclaimed_json = parse_json(&unclaimed_run.to_json_string()).unwrap();
    assert!(
        !unclaimed_json
            .as_object()
            .unwrap()
            .contains_key("runner_job_id")
    );
    assert!(
        !unclaimed_json
            .as_object()
            .unwrap()
            .contains_key("runner_attempt")
    );
    assert_eq!(
        WorkflowRun::from_json_str(&unclaimed_json.to_json_string()).unwrap(),
        unclaimed_run
    );

    let runs = WorkflowRunListResponse {
        runs: vec![run],
        count: 1,
    };
    assert_eq!(
        WorkflowRunListResponse::from_json_str(&runs.to_json_string()).unwrap(),
        runs
    );

    let ckpt = WorkflowStepCheckpointResponse {
        run_id: "wfr-0000000000000001".into(),
        tenant_id: 10,
        workflow_name: "etl".into(),
        run_status: WorkflowRunStatus::Succeeded,
        completed_at_unix_ms: Some(1010),
        step,
    };
    assert_eq!(
        WorkflowStepCheckpointResponse::from_json_str(&ckpt.to_json_string()).unwrap(),
        ckpt
    );
}

#[test]
fn mock_server_verifies_idempotency_header_and_routes() {
    let srv = MockServer::start(|req| {
        match (req.method.as_str(), req.target.as_str()) {
        ("POST", "/v1/workflows/pipe/runs") => (
            201,
            "Created",
            r#"{"run_id":"wfr-0000000000000001","tenant_id":10,"workflow_name":"pipe","workflow_generation":1,"status":"running","idempotency_key":"k-1","created_at_unix_ms":1,"updated_at_unix_ms":1,"steps":[]}"#.to_owned(),
        ),
        _ => (404, "Not Found", r#"{"error":"not_found"}"#.to_owned()),
    }
    });

    let client = Client::new(ClientConfig::new(srv.url()).with_api_key("tok")).unwrap();
    let run = client
        .start_workflow_run(
            "pipe",
            &StartWorkflowRunRequest::new().idempotency_key("k-1"),
        )
        .unwrap();
    assert_eq!(run.run_id, "wfr-0000000000000001");

    let reqs = srv.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].header("idempotency-key"), Some("k-1"));
    assert!(reqs[0].body.contains(r#""idempotency_key":"k-1""#));

    // tenant_id=0 rejected before hitting network
    let admin = AdminClient::new(ClientConfig::new(srv.url()).with_api_key("tok")).unwrap();
    assert!(matches!(
        client.list_workflows(Some(0)),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        admin.list_internal_workflows(Some(0)),
        Err(Error::InvalidInput(_))
    ));
    assert_eq!(srv.requests().len(), 1);
}

#[test]
fn mock_server_verifies_claim_runner_and_step_job_id() {
    let runner_job = JobId::new(2, 100);
    let step_job = JobId::new(2, 101);
    let runner_job_str = runner_job.to_string();
    let step_job_str = step_job.to_string();
    let runner_resp = format!(
        r#"{{"run_id":"wfr-0000000000000001","tenant_id":10,"workflow_name":"pipe","workflow_generation":1,"status":"running","created_at_unix_ms":1,"updated_at_unix_ms":2,"runner_job_id":"{runner_job_str}","runner_attempt":1,"steps":[]}}"#
    );
    let step_resp = format!(
        r#"{{"run_id":"wfr-0000000000000001","tenant_id":10,"workflow_name":"pipe","run_status":"running","step":{{"step_key":"extract","attempt":1,"status":"running","job_id":"{step_job_str}","updated_at_unix_ms":3}}}}"#
    );

    let srv = MockServer::start(
        move |req| match (req.method.as_str(), req.target.as_str()) {
            ("POST", "/internal/v1/workflows/pipe/runs/wfr-0000000000000001/runner") => {
                if req.body.contains(r#""attempt":1"#) {
                    (200, "OK", runner_resp.clone())
                } else {
                    (
                        409,
                        "Conflict",
                        r#"{"error":"runner_conflict","message":"already claimed"}"#.to_owned(),
                    )
                }
            }
            ("POST", "/internal/v1/workflows/pipe/runs/wfr-0000000000000001/steps/extract") => {
                (200, "OK", step_resp.clone())
            }
            _ => (404, "Not Found", r#"{"error":"not_found"}"#.to_owned()),
        },
    );

    let admin = AdminClient::new(ClientConfig::new(srv.url()).with_api_key("tok")).unwrap();

    // Client-side validation rejects invalid inputs before hitting the network.
    assert!(matches!(
        admin.claim_workflow_runner(
            "../bad",
            "wfr-0000000000000001",
            &ClaimWorkflowRunnerRequest::new(runner_job, 1),
        ),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        admin.claim_workflow_runner(
            "pipe",
            "..",
            &ClaimWorkflowRunnerRequest::new(runner_job, 1),
        ),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        admin.claim_workflow_runner(
            "pipe",
            "wfr-0000000000000001",
            &ClaimWorkflowRunnerRequest::new(runner_job, 0),
        ),
        Err(Error::InvalidInput(_))
    ));
    assert_eq!(srv.requests().len(), 0);

    let claimed = admin
        .claim_workflow_runner(
            "pipe",
            "wfr-0000000000000001",
            &ClaimWorkflowRunnerRequest::new(runner_job, 1),
        )
        .unwrap();
    assert_eq!(claimed.runner_job_id, Some(runner_job));
    assert_eq!(claimed.runner_attempt, 1);

    // 409 propagates as HttpStatus { status: 409, .. }.
    assert!(matches!(
        admin.claim_workflow_runner(
            "pipe",
            "wfr-0000000000000001",
            &ClaimWorkflowRunnerRequest::new(runner_job, 2),
        ),
        Err(Error::HttpStatus { status: 409, .. })
    ));

    let ckpt = admin
        .record_workflow_step(
            "pipe",
            "wfr-0000000000000001",
            "extract",
            &RecordWorkflowStepRequest::new(WorkflowStepStatus::Running)
                .attempt(1)
                .job_id(step_job),
        )
        .unwrap();
    assert_eq!(ckpt.step.job_id, Some(step_job));

    let reqs = srv.requests();
    assert_eq!(reqs.len(), 3);
    assert!(reqs[0].body.contains(&runner_job_str));
    assert!(reqs[2].body.contains(&step_job_str));
}

// ---------------------------------------------------------------------------
// Live rvisor-infra-api integration test
// ---------------------------------------------------------------------------

const ADMIN_KEY: &str = "rvk_sdk_workflows_admin";

struct LiveApi {
    child: Child,
    http: String,
    internal_http: String,
    _dir: tempfile::TempDir,
}

impl Drop for LiveApi {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn api_bin() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let profile = exe.ancestors().find(|p| {
        matches!(
            p.file_name().and_then(|s| s.to_str()),
            Some("debug" | "release")
        )
    })?;
    let bin = profile.join("rvisor-infra-api");
    bin.is_file().then_some(bin)
}

fn start_live_api() -> Option<LiveApi> {
    let Some(bin) = api_bin() else {
        if std::env::var("RVISOR_REQUIRE_LIVE_API").as_deref() == Ok("1") {
            panic!(
                "RVISOR_REQUIRE_LIVE_API=1 is set, but `rvisor-infra-api` is not built \
                 (run `cargo build --bin rvisor-infra-api`)"
            );
        }
        eprintln!("skipping: build `rvisor-infra-api` first (cargo build --bin rvisor-infra-api)");
        return None;
    };
    let dir = common::tempdir("rvisor-sdk-workflows-live-");
    let mut cmd = Command::new(bin);
    cmd.args([
        "--listen",
        "127.0.0.1:0",
        "--internal-listen",
        "127.0.0.1:0",
    ])
    .arg("--state-dir")
    .arg(dir.path().join("state"))
    .args(["--api-key", ADMIN_KEY, "--ready-timeout-ms", "200"])
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    let mut api = LiveApi {
        child: cmd.spawn().expect("spawn rvisor-infra-api"),
        http: String::new(),
        internal_http: String::new(),
        _dir: dir,
    };
    let stdout = api.child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut http = None;
    let mut internal_http = None;
    while http.is_none() || internal_http.is_none() {
        let line = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("rvisor-infra-api did not report its listening address");
        if let Some(a) = line.strip_prefix("listening=") {
            http = Some(a.to_owned());
        } else if let Some(a) = line.strip_prefix("internal_listen=") {
            internal_http = Some(a.to_owned());
        }
    }
    api.http = format!("http://{}", http.unwrap());
    api.internal_http = format!("http://{}", internal_http.unwrap());
    Some(api)
}

#[test]
fn live_api_workflows_crud_runs_steps_isolation_and_internal_discovery() {
    let Some(api) = start_live_api() else {
        return;
    };

    let unauth = Client::new(ClientConfig::new(&api.http)).unwrap();
    let unauth_internal = AdminClient::new(ClientConfig::new(&api.internal_http)).unwrap();
    let admin = Client::new(ClientConfig::new(&api.http).with_api_key(ADMIN_KEY)).unwrap();
    let admin_internal =
        AdminClient::new(ClientConfig::new(&api.internal_http).with_api_key(ADMIN_KEY)).unwrap();

    // Create two tenants with API keys.
    let mut t1_req = CreateTenantRequest::new(101);
    t1_req.name = Some("wf-tenant-a".into());
    t1_req.issue_key = true;
    let t1 = admin_internal
        .create_tenant(&t1_req)
        .expect("create tenant A");
    let key_a = t1.api_key.expect("tenant A key");
    let client_a = Client::new(ClientConfig::new(&api.http).with_api_key(&key_a)).unwrap();
    let internal_a =
        AdminClient::new(ClientConfig::new(&api.internal_http).with_api_key(&key_a)).unwrap();

    let mut t2_req = CreateTenantRequest::new(202);
    t2_req.name = Some("wf-tenant-b".into());
    t2_req.issue_key = true;
    let t2 = admin_internal
        .create_tenant(&t2_req)
        .expect("create tenant B");
    let client_b =
        Client::new(ClientConfig::new(&api.http).with_api_key(t2.api_key.expect("tenant B key")))
            .unwrap();

    // 1. Fail-closed auth (401 unauthenticated).
    assert!(matches!(
        unauth.list_workflows(None),
        Err(Error::HttpStatus { status: 401, .. })
    ));
    assert!(matches!(
        unauth_internal.list_internal_workflows(None),
        Err(Error::HttpStatus { status: 401, .. })
    ));

    // 2. Definition CRUD + PATCH null clearing.
    let created = client_a
        .create_workflow(
            &CreateWorkflowRequest::new("nightly-etl")
                .description("extract and load")
                .entry_function("etl-main")
                .steps(vec!["extract".into(), "load".into()])
                .max_retries(5)
                .timeout_ms(120_000)
                .tier(JobTier::Spot),
        )
        .expect("create workflow");
    assert_eq!(created.name, "nightly-etl");
    assert_eq!(created.tenant_id, 101);
    assert_eq!(created.description.as_deref(), Some("extract and load"));
    assert_eq!(created.entry_function.as_deref(), Some("etl-main"));
    assert_eq!(created.steps, vec!["extract", "load"]);
    assert_eq!(created.max_retries, 5);
    assert_eq!(created.timeout_ms, 120_000);
    assert_eq!(created.tier, JobTier::Spot);
    assert_eq!(created.runtime, JobRuntime::Rvisor);
    assert!(created.enabled);

    // Duplicate create -> 409.
    assert!(matches!(
        client_a.create_workflow(&CreateWorkflowRequest::new("nightly-etl")),
        Err(Error::HttpStatus { status: 409, .. })
    ));

    let fetched = client_a
        .get_workflow("nightly-etl", None)
        .expect("get workflow");
    assert_eq!(fetched, created);

    let list_a = client_a.list_workflows(None).expect("list workflows");
    assert_eq!(list_a.count, 1);
    assert_eq!(list_a.workflows[0].name, "nightly-etl");

    // PATCH: update description & tier, clear entry_function via null, disable workflow.
    let patched = client_a
        .patch_workflow(
            "nightly-etl",
            &PatchWorkflowRequest::new()
                .description("updated desc")
                .clear_entry_function()
                .enabled(false)
                .tier(JobTier::Batch)
                .max_retries(2)
                .timeout_ms(60_000),
        )
        .expect("patch workflow");
    assert_eq!(patched.description.as_deref(), Some("updated desc"));
    assert_eq!(patched.entry_function, None);
    assert!(!patched.enabled);
    assert_eq!(patched.tier, JobTier::Batch);
    assert_eq!(patched.max_retries, 2);
    assert_eq!(patched.timeout_ms, 60_000);

    // Disabled workflow refuses new run (409).
    assert!(matches!(
        client_a.start_workflow_run("nightly-etl", &StartWorkflowRunRequest::new()),
        Err(Error::HttpStatus { status: 409, .. })
    ));

    // Re-enable workflow.
    let reenabled = client_a
        .patch_workflow("nightly-etl", &PatchWorkflowRequest::new().enabled(true))
        .expect("re-enable");
    assert!(reenabled.enabled);

    // 3. Run lifecycle: idempotency, durable step checkpoints, completion, cancel.
    let run1 = client_a
        .start_workflow_run(
            "nightly-etl",
            &StartWorkflowRunRequest::new().idempotency_key("idem-run-1"),
        )
        .expect("start run 1");
    assert_eq!(run1.status, WorkflowRunStatus::Running);
    assert_eq!(run1.idempotency_key.as_deref(), Some("idem-run-1"));
    assert_eq!(run1.runner_job_id, None);
    assert_eq!(run1.runner_attempt, 0);

    // Idempotent replay returns same run_id (HTTP 200).
    let run1_replay = client_a
        .start_workflow_run(
            "nightly-etl",
            &StartWorkflowRunRequest::new().idempotency_key("idem-run-1"),
        )
        .expect("idempotent replay");
    assert_eq!(run1_replay.run_id, run1.run_id);

    // Claim runner ownership: attempt 1 -> idempotent retry -> conflict -> takeover -> stale.
    let runner_a = JobId::new(1, 1001);
    let runner_b = JobId::new(1, 1002);
    let step_job = JobId::new(1, 2001);

    let claimed_a1 = admin_internal
        .claim_workflow_runner(
            "nightly-etl",
            &run1.run_id,
            &ClaimWorkflowRunnerRequest::new(runner_a, 1).tenant_id(101),
        )
        .expect("claim runner attempt 1");
    assert_eq!(claimed_a1.runner_job_id, Some(runner_a));
    assert_eq!(claimed_a1.runner_attempt, 1);

    // Idempotent retry by the same runner at the same attempt succeeds.
    let claimed_a1_retry = admin_internal
        .claim_workflow_runner(
            "nightly-etl",
            &run1.run_id,
            &ClaimWorkflowRunnerRequest::new(runner_a, 1).tenant_id(101),
        )
        .expect("idempotent claim runner retry");
    assert_eq!(claimed_a1_retry.runner_job_id, Some(runner_a));
    assert_eq!(claimed_a1_retry.runner_attempt, 1);

    // Different runner at same attempt -> 409 runner_conflict.
    assert!(matches!(
        admin_internal.claim_workflow_runner(
            "nightly-etl",
            &run1.run_id,
            &ClaimWorkflowRunnerRequest::new(runner_b, 1).tenant_id(101),
        ),
        Err(Error::HttpStatus { status: 409, .. })
    ));

    // Takeover by runner_b at attempt 2 succeeds.
    let claimed_b2 = admin_internal
        .claim_workflow_runner(
            "nightly-etl",
            &run1.run_id,
            &ClaimWorkflowRunnerRequest::new(runner_b, 2).tenant_id(101),
        )
        .expect("claim runner takeover attempt 2");
    assert_eq!(claimed_b2.runner_job_id, Some(runner_b));
    assert_eq!(claimed_b2.runner_attempt, 2);

    // Stale attempt 1 from runner_a -> 409 stale_runner_attempt.
    assert!(matches!(
        admin_internal.claim_workflow_runner(
            "nightly-etl",
            &run1.run_id,
            &ClaimWorkflowRunnerRequest::new(runner_a, 1).tenant_id(101),
        ),
        Err(Error::HttpStatus { status: 409, .. })
    ));

    // Record step checkpoints: pending -> running (with job_id) -> succeeded with 64-hex digest.
    let digest = "0123456789abcdef".repeat(4);
    admin_internal
        .record_workflow_step(
            "nightly-etl",
            &run1.run_id,
            "extract",
            &RecordWorkflowStepRequest::new(WorkflowStepStatus::Pending)
                .tenant_id(101)
                .attempt(1),
        )
        .expect("step pending");
    let running_ckpt = admin_internal
        .record_workflow_step(
            "nightly-etl",
            &run1.run_id,
            "extract",
            &RecordWorkflowStepRequest::new(WorkflowStepStatus::Running)
                .tenant_id(101)
                .attempt(1)
                .job_id(step_job),
        )
        .expect("step running");
    assert_eq!(running_ckpt.step.job_id, Some(step_job));
    let ckpt = admin_internal
        .record_workflow_step(
            "nightly-etl",
            &run1.run_id,
            "extract",
            &RecordWorkflowStepRequest::new(WorkflowStepStatus::Succeeded)
                .tenant_id(101)
                .attempt(1)
                .output_digest(&digest)
                .job_id(step_job),
        )
        .expect("step succeeded");
    assert_eq!(ckpt.step.output_digest.as_deref(), Some(digest.as_str()));
    assert_eq!(ckpt.step.job_id, Some(step_job));
    assert_eq!(ckpt.run_status, WorkflowRunStatus::Running);

    let fetched_run = client_a
        .get_workflow_run("nightly-etl", &run1.run_id, None)
        .expect("get run with runner and step job_id");
    assert_eq!(fetched_run.runner_job_id, Some(runner_b));
    assert_eq!(fetched_run.runner_attempt, 2);
    assert_eq!(fetched_run.steps[0].job_id, Some(step_job));

    // Complete run via final step.
    let done = admin_internal
        .record_workflow_step(
            "nightly-etl",
            &run1.run_id,
            "load",
            &RecordWorkflowStepRequest::new(WorkflowStepStatus::Succeeded)
                .tenant_id(101)
                .attempt(1)
                .complete_run(WorkflowRunStatus::Succeeded),
        )
        .expect("complete run");
    assert_eq!(done.run_status, WorkflowRunStatus::Succeeded);
    assert!(done.completed_at_unix_ms.is_some());

    // Terminal run refuses further runner claims, step mutations & cancel (409).
    assert!(matches!(
        admin_internal.claim_workflow_runner(
            "nightly-etl",
            &run1.run_id,
            &ClaimWorkflowRunnerRequest::new(runner_b, 3).tenant_id(101),
        ),
        Err(Error::HttpStatus { status: 409, .. })
    ));
    assert!(matches!(
        admin_internal.record_workflow_step(
            "nightly-etl",
            &run1.run_id,
            "extra",
            &RecordWorkflowStepRequest::new(WorkflowStepStatus::Pending).tenant_id(101),
        ),
        Err(Error::HttpStatus { status: 409, .. })
    ));
    assert!(matches!(
        client_a.cancel_workflow_run("nightly-etl", &run1.run_id, None),
        Err(Error::HttpStatus { status: 409, .. })
    ));

    // Start a second run and cancel it idempotently.
    let run2 = client_a
        .start_workflow_run("nightly-etl", &StartWorkflowRunRequest::new())
        .expect("start run 2");
    let cancelled1 = client_a
        .cancel_workflow_run("nightly-etl", &run2.run_id, None)
        .expect("cancel run 2");
    assert_eq!(cancelled1.status, WorkflowRunStatus::Cancelled);
    let cancelled2 = client_a
        .cancel_workflow_run("nightly-etl", &run2.run_id, None)
        .expect("idempotent cancel run 2");
    assert_eq!(cancelled2.status, WorkflowRunStatus::Cancelled);

    // 4. Tenant isolation (404 zero existence oracle, 403 cross-tenant override, 403 runtime=bare).
    assert!(matches!(
        client_b.get_workflow("nightly-etl", None),
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        client_b.get_workflow_run("nightly-etl", &run1.run_id, None),
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        client_b.list_workflows(Some(101)),
        Err(Error::HttpStatus { status: 403, .. })
    ));
    assert!(matches!(
        client_b.create_workflow(&CreateWorkflowRequest::new("bare-try").runtime(JobRuntime::Bare)),
        Err(Error::HttpStatus { status: 403, .. })
    ));
    assert!(matches!(
        internal_a.list_internal_workflows(None),
        Err(Error::HttpStatus { status: 403, .. })
    ));

    // 5. Admin runtime=bare + /internal/v1/workflows discovery.
    let ops_wf = admin
        .create_workflow(
            &CreateWorkflowRequest::new("ops-wf")
                .tenant_id(202)
                .runtime(JobRuntime::Bare)
                .tier(JobTier::OnDemand),
        )
        .expect("admin create bare workflow");
    assert_eq!(ops_wf.runtime, JobRuntime::Bare);
    assert_eq!(ops_wf.tenant_id, 202);

    let all_internal = admin_internal
        .list_internal_workflows(None)
        .expect("admin list internal workflows");
    assert_eq!(all_internal.count, 2);

    let filtered_internal = admin_internal
        .list_internal_workflows(Some(202))
        .expect("admin list internal workflows filtered");
    assert_eq!(filtered_internal.count, 1);
    assert_eq!(filtered_internal.workflows[0].name, "ops-wf");

    // 6. Delete cancels active runs while preserving historical runs.
    let run3 = client_a
        .start_workflow_run("nightly-etl", &StartWorkflowRunRequest::new())
        .expect("start run 3");
    let del = client_a
        .delete_workflow("nightly-etl", None)
        .expect("delete workflow");
    assert!(del.deleted);

    // Definition is gone (404), but historical run remains queryable as cancelled.
    assert!(matches!(
        client_a.get_workflow("nightly-etl", None),
        Err(Error::NotFound { .. })
    ));
    let hist = client_a
        .get_workflow_run("nightly-etl", &run3.run_id, None)
        .expect("get historical run");
    assert_eq!(hist.status, WorkflowRunStatus::Cancelled);

    // Step mutation on cancelled historical run -> 409.
    assert!(matches!(
        admin_internal.record_workflow_step(
            "nightly-etl",
            &run3.run_id,
            "extract",
            &RecordWorkflowStepRequest::new(WorkflowStepStatus::Running).tenant_id(101),
        ),
        Err(Error::HttpStatus { status: 409, .. })
    ));

    let hist_list = client_a
        .list_workflow_runs("nightly-etl", None)
        .expect("list historical runs");
    assert_eq!(hist_list.count, 3);
}
