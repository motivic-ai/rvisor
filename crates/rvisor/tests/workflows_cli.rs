#![forbid(unsafe_code)]

//! Hermetic CLI integration tests for `rvisor workflow` (`create`, `get`, `ls`, `update`,
//! `delete`, `run`, `runs`, `run-get`, `run-cancel`, `step`).

use rvisor::json::{JsonValue, parse_json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

#[derive(Clone, Debug)]
struct CapturedReq {
    method: String,
    target: String,
    body: String,
}

type Handler = Arc<dyn Fn(&CapturedReq) -> (u16, &'static str, String) + Send + Sync + 'static>;

struct MockApi {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    captured: Arc<Mutex<Vec<CapturedReq>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockApi {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&CapturedReq) -> (u16, &'static str, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let captured = Arc::new(Mutex::new(Vec::new()));
        let cap_bg = Arc::clone(&captured);
        let handler: Handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_bg.load(Ordering::Acquire) {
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
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let req = CapturedReq {
                    method,
                    target,
                    body: String::from_utf8_lossy(&body).into_owned(),
                };
                cap_bg.lock().unwrap().push(req.clone());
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
            stop,
            captured,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn requests(&self) -> Vec<CapturedReq> {
        self.captured.lock().unwrap().clone()
    }
}

impl Drop for MockApi {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn cli_workflow_commands_roundtrip_and_formatting() {
    let wf_json = r#"{"id":"wf-00000000000000000001","tenant_id":10,"name":"nightly-etl","generation":1,"description":"etl job","entry_function":"etl-fn","steps":["extract","load"],"max_retries":3,"timeout_ms":60000,"enabled":true,"tier":"spot","runtime":"warden","created_at_unix_ms":1000,"updated_at_unix_ms":1001}"#;
    let wf_cleared_json = r#"{"id":"wf-00000000000000000001","tenant_id":10,"name":"nightly-etl","generation":1,"steps":["extract","load"],"max_retries":3,"timeout_ms":60000,"enabled":false,"tier":"batch","runtime":"warden","created_at_unix_ms":1000,"updated_at_unix_ms":1002}"#;
    let run_running_json = r#"{"run_id":"wf-run-00000000000000000001","tenant_id":10,"workflow_name":"nightly-etl","workflow_generation":1,"status":"running","idempotency_key":"idem-1","created_at_unix_ms":1003,"updated_at_unix_ms":1003,"steps":[]}"#;
    let run_cancelled_json = r#"{"run_id":"wf-run-00000000000000000001","tenant_id":10,"workflow_name":"nightly-etl","workflow_generation":1,"status":"cancelled","idempotency_key":"idem-1","created_at_unix_ms":1003,"updated_at_unix_ms":1004,"completed_at_unix_ms":1004,"steps":[]}"#;
    let step_json = r#"{"run_id":"wf-run-00000000000000000001","tenant_id":10,"workflow_name":"nightly-etl","run_status":"succeeded","completed_at_unix_ms":1005,"step":{"step_key":"extract","attempt":1,"status":"succeeded","output_digest":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","updated_at_unix_ms":1005}}"#;

    let api = MockApi::start(
        move |req| match (req.method.as_str(), req.target.as_str()) {
            ("POST", "/v1/workflows") => (201, "Created", wf_json.to_owned()),
            ("GET", "/v1/workflows") => (
                200,
                "OK",
                format!(r#"{{"workflows":[{wf_json}],"count":1}}"#),
            ),
            ("GET", "/internal/v1/workflows?tenant_id=10") => (
                200,
                "OK",
                format!(r#"{{"workflows":[{wf_json}],"count":1}}"#),
            ),
            ("GET", "/v1/workflows/nightly-etl") => (200, "OK", wf_json.to_owned()),
            ("PATCH", "/v1/workflows/nightly-etl") => (200, "OK", wf_cleared_json.to_owned()),
            ("DELETE", "/v1/workflows/nightly-etl") => (
                200,
                "OK",
                r#"{"deleted":true,"id":"wf-00000000000000000001"}"#.to_owned(),
            ),
            ("POST", "/v1/workflows/nightly-etl/runs") => {
                (201, "Created", run_running_json.to_owned())
            }
            ("GET", "/v1/workflows/nightly-etl/runs") => (
                200,
                "OK",
                format!(r#"{{"runs":[{run_running_json},{run_cancelled_json}],"count":2}}"#),
            ),
            ("GET", "/v1/workflows/nightly-etl/runs/wf-run-00000000000000000001") => {
                (200, "OK", run_running_json.to_owned())
            }
            ("POST", "/v1/workflows/nightly-etl/runs/wf-run-00000000000000000001/cancel") => {
                (200, "OK", run_cancelled_json.to_owned())
            }
            (
                "POST",
                "/internal/v1/workflows/nightly-etl/runs/wf-run-00000000000000000001/steps/extract",
            ) => (200, "OK", step_json.to_owned()),
            _ => (404, "Not Found", r#"{"error":"not_found"}"#.to_owned()),
        },
    );

    let url = api.url();

    // 1. create (--json)
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            "k",
            "workflow",
            "create",
            "nightly-etl",
            "--description",
            "etl job",
            "--entry-function",
            "etl-fn",
            "--step",
            "extract",
            "--step",
            "load",
            "--tier",
            "spot",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let created = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        created
            .as_object()
            .unwrap()
            .get("name")
            .and_then(JsonValue::as_str),
        Some("nightly-etl")
    );

    // 2. ls (human) + ls --internal --tenant-id 10 (--json)
    let out = Command::new(rvisor_bin())
        .args(["--url", &url, "--api-key", "k", "workflow", "ls"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let human_ls = String::from_utf8_lossy(&out.stdout);
    assert!(human_ls.contains("nightly-etl"));
    assert!(human_ls.contains("spot"));

    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            "k",
            "workflow",
            "ls",
            "--internal",
            "--tenant-id",
            "10",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    // 3. update with --clear-description and --clear-entry-function
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            "k",
            "workflow",
            "update",
            "nightly-etl",
            "--clear-description",
            "--clear-entry-function",
            "--disabled",
            "--tier",
            "batch",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let patch_req = api
        .requests()
        .into_iter()
        .find(|r| r.method == "PATCH")
        .expect("PATCH request");
    assert!(patch_req.body.contains(r#""description":null"#));
    assert!(patch_req.body.contains(r#""entry_function":null"#));
    assert!(patch_req.body.contains(r#""enabled":false"#));

    // 4. run + runs --status cancelled + run-get + step + run-cancel + delete
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            "k",
            "workflow",
            "run",
            "nightly-etl",
            "--idempotency-key",
            "idem-1",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            "k",
            "workflow",
            "runs",
            "nightly-etl",
            "--status",
            "cancelled",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let filtered = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        filtered
            .as_object()
            .unwrap()
            .get("count")
            .and_then(JsonValue::as_u64),
        Some(1)
    );

    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            "k",
            "workflow",
            "run-get",
            "nightly-etl",
            "wf-run-00000000000000000001",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("wf-run-00000000000000000001"));

    let digest = "0123456789abcdef".repeat(4);
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            "k",
            "workflow",
            "step",
            "nightly-etl",
            "wf-run-00000000000000000001",
            "extract",
            "--status",
            "succeeded",
            "--attempt",
            "1",
            "--output-digest",
            &digest,
            "--complete-run",
            "succeeded",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            "k",
            "workflow",
            "run-cancel",
            "nightly-etl",
            "wf-run-00000000000000000001",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "--api-key",
            "k",
            "workflow",
            "delete",
            "nightly-etl",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("deleted workflow wf-00000000000000000001")
    );
}

#[test]
fn cli_workflow_usage_and_validation_errors_exit_2() {
    for args in [
        vec!["workflow", "create"],
        vec![
            "workflow",
            "update",
            "wf",
            "--description",
            "a",
            "--clear-description",
        ],
        vec![
            "workflow",
            "update",
            "wf",
            "--entry-function",
            "a",
            "--clear-entry-function",
        ],
        vec!["workflow", "update", "wf", "--enabled", "--disabled"],
        vec!["workflow", "step", "wf", "wfr-1", "s1"],
        vec!["workflow", "runs", "wf", "--status", "bogus"],
    ] {
        let out = Command::new(rvisor_bin()).args(&args).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {:?}, got {:?}, stderr={}",
            args,
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
