#![forbid(unsafe_code)]

//! Live CLI integration tests for `#689` CLI surface:
//! 1. `rvisor -V` / `rvisor --version` (`rvisor v1`, zero network).
//! 2. `rvisor version [--json]` (`GET /v1/version`).
//! 3. `rvisor sandbox create` with `#794` scheduling constraint flags (wire JSON + client-side validation).
//! 4. `rvisor sandbox attach-ticket <ID> [--kind pty|exec] [--offset N] [--kill-on-close] [--json]` (`POST /v1/sandboxes/<id>/attach-ticket`).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_protocol::{BINARY_VERSION, BINARY_VERSION_TAG};
use rvisor_sdk::{JsonValue, parse_json};

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

fn json_f64(val: &JsonValue) -> Option<f64> {
    match val {
        JsonValue::Number(n) => Some(n.as_f64()),
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct CapturedRequest {
    method: String,
    path: String,
    body: String,
}

struct MockApiServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockApiServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local_addr");
        listener.set_nonblocking(true).expect("set_nonblocking");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let requests_c = Arc::clone(&requests);
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        handle_conn(stream, &requests_c);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn take_requests(&self) -> Vec<CapturedRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

impl Drop for MockApiServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_conn(mut stream: TcpStream, requests: &Arc<Mutex<Vec<CapturedRequest>>>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });

    let mut req_line = String::new();
    if reader.read_line(&mut req_line).is_err() || req_line.is_empty() {
        return;
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("").to_owned();

    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            return;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse::<usize>().unwrap_or(0);
        }
    }

    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body_bytes).is_err() {
        return;
    }
    let body = String::from_utf8_lossy(&body_bytes).into_owned();

    requests.lock().unwrap().push(CapturedRequest {
        method: method.clone(),
        path: path.clone(),
        body,
    });

    let (status, resp_body) = match (method.as_str(), path.as_str()) {
        ("GET", "/v1/version") => (
            "200 OK",
            format!(
                r#"{{"binary_version":{BINARY_VERSION},"binary_version_tag":"{BINARY_VERSION_TAG}","protocol_version":1,"record_version":2}}"#
            ),
        ),
        ("POST", "/v1/sandboxes") => (
            "201 Created",
            r#"{"job_id":"job-000000000000001a","state":"running","tier":"on-demand","runtime":"rvisor"}"#.to_owned(),
        ),
        ("POST", "/v1/sandboxes/job-000000000000001a/attach-ticket") => (
            "200 OK",
            r#"{"ticket":"ed25519.mock.ticket","target_addr":"127.0.0.1:7443","target_kind":"worker","session_id":"0123456789abcdef0123456789abcdef","expires_at_unix_ms":1900000000000,"fallback_attach_url":"/v1/sandboxes/job-000000000000001a/attach"}"#.to_owned(),
        ),
        _ => (
            "404 Not Found",
            r#"{"error":"not_found","message":"route not mocked"}"#.to_owned(),
        ),
    };

    let resp = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: application/json\r\n\
         X-Rvisor-Binary-Version: {BINARY_VERSION_TAG}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {resp_body}",
        resp_body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

#[test]
fn cli_binary_version_flags_zero_network() {
    for flag in ["-V", "--version"] {
        let out = Command::new(rvisor_bin())
            .env_remove("RVISOR_API_URL")
            .env_remove("RVISOR_RPC_URL")
            .arg(flag)
            .output()
            .expect("run rvisor version flag");
        assert!(
            out.status.success(),
            "flag={flag} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("rvisor {BINARY_VERSION_TAG}\n")
        );
    }
}

#[test]
fn cli_version_subcommand_json_and_human() {
    let srv = MockApiServer::start();
    let url = srv.url();

    // JSON output
    let out = Command::new(rvisor_bin())
        .args(["--url", &url, "version", "--json"])
        .output()
        .expect("run rvisor version --json");
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).expect("valid JSON");
    let root = val.as_object().expect("JSON object");
    let client = root.get("client").and_then(JsonValue::as_object).unwrap();
    assert_eq!(
        client.get("binary_version").and_then(JsonValue::as_u64),
        Some(BINARY_VERSION)
    );
    assert_eq!(
        client.get("binary_version_tag").and_then(JsonValue::as_str),
        Some(BINARY_VERSION_TAG)
    );
    let server = root.get("server").and_then(JsonValue::as_object).unwrap();
    assert_eq!(
        server.get("binary_version").and_then(JsonValue::as_u64),
        Some(BINARY_VERSION)
    );
    assert_eq!(
        server.get("binary_version_tag").and_then(JsonValue::as_str),
        Some(BINARY_VERSION_TAG)
    );
    assert_eq!(
        server.get("protocol_version").and_then(JsonValue::as_u64),
        Some(1)
    );
    assert_eq!(
        server.get("record_version").and_then(JsonValue::as_u64),
        Some(2)
    );
    assert_eq!(
        server.get("header_tag").and_then(JsonValue::as_str),
        Some(BINARY_VERSION_TAG)
    );

    // Human-readable output
    let out_human = Command::new(rvisor_bin())
        .args(["--url", &url, "version"])
        .output()
        .expect("run rvisor version");
    assert!(out_human.status.success());
    let stdout_human = String::from_utf8_lossy(&out_human.stdout);
    assert!(stdout_human.contains(&format!("client: {BINARY_VERSION_TAG}")));
    assert!(stdout_human.contains(&format!("server: {BINARY_VERSION_TAG}")));
    assert!(stdout_human.contains("protocol_version=1"));

    let reqs = srv.take_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(reqs[0].path, "/v1/version");
}

#[test]
fn cli_sandbox_create_with_794_constraints_wire_json_and_validation() {
    let srv = MockApiServer::start();
    let url = srv.url();

    // Valid full #794 constraints sent via `rvisor sandbox create`
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "sandbox",
            "create",
            "--arch",
            "x86_64",
            "--os",
            "linux",
            "--cpu-caps",
            "avx2,fma",
            "--cpu-caps",
            "avx512f",
            "--cpu-score",
            "1.5",
            "--cpu",
            "zen5",
            "--gpu",
            "h100:2",
            "--region",
            "us-west",
            "--vcpus",
            "1.5",
            "--vcpus-limit",
            "4.0",
            "--ram-mib",
            "512",
            "--ram-mib-limit",
            "2048",
            "--disk-gib",
            "20",
            "--json",
        ])
        .output()
        .expect("run sandbox create with constraints");
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let reqs = srv.take_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(reqs[0].path, "/v1/sandboxes");

    let wire = parse_json(&reqs[0].body).expect("valid wire JSON");
    let obj = wire.as_object().expect("JSON object");
    assert_eq!(obj.get("arch").and_then(JsonValue::as_str), Some("x86_64"));
    assert_eq!(obj.get("os").and_then(JsonValue::as_str), Some("linux"));
    let caps: Vec<&str> = obj
        .get("cpu_caps")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(caps, vec!["avx2", "fma", "avx512f"]);
    assert_eq!(obj.get("cpu_perf").and_then(json_f64), Some(1.5));
    assert_eq!(
        obj.get("cpu_class").and_then(JsonValue::as_str),
        Some("zen5")
    );
    let gpu = obj.get("gpu").and_then(JsonValue::as_object).unwrap();
    assert_eq!(gpu.get("kind").and_then(JsonValue::as_str), Some("h100"));
    assert_eq!(gpu.get("count").and_then(JsonValue::as_u64), Some(2));
    assert_eq!(
        obj.get("region").and_then(JsonValue::as_str),
        Some("us-west")
    );
    assert_eq!(obj.get("vcpus").and_then(json_f64), Some(1.5));
    assert_eq!(obj.get("vcpus_limit").and_then(json_f64), Some(4.0));
    assert_eq!(obj.get("ram_mib").and_then(JsonValue::as_u64), Some(512));
    assert_eq!(
        obj.get("ram_mib_limit").and_then(JsonValue::as_u64),
        Some(2048)
    );
    assert_eq!(
        obj.get("disk_mib").and_then(JsonValue::as_u64),
        Some(20_480)
    );
    assert_eq!(obj.get("sensitive"), None);

    // Sensitive sandbox sends `"sensitive": true` and omits burst limit fields.
    let out_sens = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "sandbox",
            "create",
            "--vcpus",
            "2.0",
            "--ram-mib",
            "1024",
            "--sensitive",
            "--json",
        ])
        .output()
        .expect("run sensitive sandbox create");
    assert!(
        out_sens.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out_sens.stdout),
        String::from_utf8_lossy(&out_sens.stderr)
    );
    let sens_reqs = srv.take_requests();
    assert_eq!(sens_reqs.len(), 1);
    let sens_wire = parse_json(&sens_reqs[0].body).expect("valid wire JSON");
    let sens_obj = sens_wire.as_object().expect("JSON object");
    assert_eq!(
        sens_obj.get("sensitive").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(sens_obj.get("vcpus").and_then(json_f64), Some(2.0));
    assert_eq!(sens_obj.get("vcpus_limit"), None);
    assert_eq!(
        sens_obj.get("ram_mib").and_then(JsonValue::as_u64),
        Some(1024)
    );
    assert_eq!(sens_obj.get("ram_mib_limit"), None);

    // Invalid constraints fail client-side with exit code 2 and ZERO network requests.
    for bad in [
        &[
            "sandbox",
            "create",
            "--sensitive",
            "--vcpus",
            "1.0",
            "--vcpus-limit",
            "2.0",
        ][..],
        &["sandbox", "create", "--vcpus", "0.05"][..],
        &["sandbox", "create", "--cpu-millis", "500", "--vcpus", "1.0"][..],
        &["sandbox", "create", "--arch", "arm64"][..],
    ] {
        let out = Command::new(rvisor_bin())
            .arg("--url")
            .arg(&url)
            .args(bad)
            .output()
            .expect("run invalid create");
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {bad:?}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&out.stderr).trim().is_empty(),
            "expected helpful error message for {bad:?}"
        );
    }
    assert!(
        srv.take_requests().is_empty(),
        "invalid constraints must not hit the network"
    );
}

#[test]
fn cli_sandbox_attach_ticket_json_and_human() {
    let srv = MockApiServer::start();
    let url = srv.url();

    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "sandbox",
            "attach-ticket",
            "job-000000000000001a",
            "--kind",
            "exec",
            "--offset",
            "128",
            "--kill-on-close",
            "--json",
        ])
        .output()
        .expect("run attach-ticket --json");
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).expect("valid JSON");
    let obj = val.as_object().unwrap();
    assert_eq!(
        obj.get("job_id").and_then(JsonValue::as_str),
        Some("job-000000000000001a")
    );
    assert_eq!(
        obj.get("ticket").and_then(JsonValue::as_str),
        Some("ed25519.mock.ticket")
    );
    assert_eq!(
        obj.get("target_addr").and_then(JsonValue::as_str),
        Some("127.0.0.1:7443")
    );
    assert_eq!(
        obj.get("target_kind").and_then(JsonValue::as_str),
        Some("worker")
    );
    assert_eq!(
        obj.get("session_id").and_then(JsonValue::as_str),
        Some("0123456789abcdef0123456789abcdef")
    );
    assert_eq!(
        obj.get("expires_at_unix_ms").and_then(JsonValue::as_u64),
        Some(1_900_000_000_000)
    );
    assert_eq!(
        obj.get("fallback_attach_url").and_then(JsonValue::as_str),
        Some("/v1/sandboxes/job-000000000000001a/attach")
    );

    let reqs = srv.take_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(
        reqs[0].path,
        "/v1/sandboxes/job-000000000000001a/attach-ticket"
    );
    let req_wire = parse_json(&reqs[0].body).expect("valid request JSON");
    let req_obj = req_wire.as_object().unwrap();
    assert_eq!(
        req_obj.get("kind").and_then(JsonValue::as_str),
        Some("exec")
    );
    assert_eq!(req_obj.get("offset").and_then(JsonValue::as_u64), Some(128));
    assert_eq!(
        req_obj.get("kill_on_close").and_then(JsonValue::as_bool),
        Some(true)
    );

    // Human-readable output
    let out_human = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "sandbox",
            "attach-ticket",
            "job-000000000000001a",
        ])
        .output()
        .expect("run attach-ticket human");
    assert!(out_human.status.success());
    let stdout_human = String::from_utf8_lossy(&out_human.stdout);
    assert!(stdout_human.contains("job_id: job-000000000000001a"));
    assert!(stdout_human.contains("target_addr: 127.0.0.1:7443"));
    assert!(
        stdout_human.contains("fallback_attach_url: /v1/sandboxes/job-000000000000001a/attach")
    );
    assert!(stdout_human.contains("ticket: ed25519.mock.ticket"));
}
