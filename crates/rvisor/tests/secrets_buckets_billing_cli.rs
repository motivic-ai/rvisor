#![forbid(unsafe_code)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-cli-test-{prefix}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    target: String,
    body: String,
}

type Handler = Box<dyn Fn(&RecordedRequest) -> (u16, String) + Send + Sync>;

struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(handler: Handler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking listener");
        let addr = listener.local_addr().expect("local_addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let reqs_bg = Arc::clone(&requests);
        let stop_bg = Arc::clone(&shutdown);
        let handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        if let Some(rec) = read_request(&mut stream) {
                            reqs_bg.lock().unwrap().push(rec.clone());
                            let (status, body) = handler(&rec);
                            let reason = match status {
                                200 => "OK",
                                201 => "Created",
                                404 => "Not Found",
                                _ => "Error",
                            };
                            let resp = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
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
            base_url: format!("http://{addr}"),
            requests,
            shutdown,
            handle: Some(handle),
        }
    }

    fn recorded(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_request(stream: &mut std::net::TcpStream) -> Option<RecordedRequest> {
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    if reader.read_line(&mut first).ok()? == 0 {
        return None;
    }
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse::<usize>().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body).ok()?;
    }
    Some(RecordedRequest {
        method,
        target,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

#[test]
fn cli_secret_crud_never_echoes_secret_value() {
    let server = MockServer::start(Box::new(|req| {
        match (req.method.as_str(), req.target.as_str()) {
        ("PUT", "/v1/secrets/API_TOKEN") => (
            200,
            r#"{"name":"API_TOKEN","version":2,"description":"ci","allowed_hosts":["api.example.com"],"created_unix_ms":100,"updated_unix_ms":200}"#.into(),
        ),
        ("GET", "/v1/secrets/API_TOKEN") => (
            200,
            r#"{"name":"API_TOKEN","version":2,"description":"ci","allowed_hosts":["api.example.com"],"created_unix_ms":100,"updated_unix_ms":200}"#.into(),
        ),
        ("GET", "/v1/secrets?cursor=p1&limit=5") => (
            200,
            r#"{"items":[{"name":"API_TOKEN","version":2,"created_unix_ms":100,"updated_unix_ms":200}],"next_cursor":"p2"}"#.into(),
        ),
        ("DELETE", "/v1/secrets/API_TOKEN") => (
            200,
            r#"{"deleted":true,"id":"API_TOKEN"}"#.into(),
        ),
        _ => (404, r#"{"error":"not_found","message":"unexpected"}"#.into()),
    }
    }));

    let secret_val = "super-sensitive-never-print-me-999";
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &server.base_url,
            "secret",
            "set",
            "API_TOKEN",
            "--value",
            secret_val,
            "--description",
            "ci",
            "--allowed-host",
            "api.example.com",
            "--json",
        ])
        .output()
        .expect("run secret set");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stdout.contains(secret_val));
    assert!(!stderr.contains(secret_val));
    assert!(stdout.contains("\"name\":\"API_TOKEN\""));

    // --value-file from fresh tempdir
    let tmp = TempDirGuard::new("secret-file");
    let file_path = tmp.path.join("val.txt");
    fs::write(&file_path, format!("{secret_val}\n")).expect("write secret file");
    let out_file = Command::new(rvisor_bin())
        .args([
            "--url",
            &server.base_url,
            "secret",
            "set",
            "API_TOKEN",
            "--value-file",
            file_path.to_str().unwrap(),
        ])
        .output()
        .expect("run secret set --value-file");
    assert!(out_file.status.success());
    assert!(!String::from_utf8_lossy(&out_file.stdout).contains(secret_val));

    // --value-stdin
    let mut child = Command::new(rvisor_bin())
        .args([
            "--url",
            &server.base_url,
            "secret",
            "set",
            "API_TOKEN",
            "--value-stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn secret set --value-stdin");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{secret_val}\n").as_bytes())
        .expect("write stdin");
    let out_stdin = child.wait_with_output().expect("wait stdin");
    assert!(out_stdin.status.success());
    assert!(!String::from_utf8_lossy(&out_stdin.stdout).contains(secret_val));

    // get, ls, delete
    let out_get = Command::new(rvisor_bin())
        .args(["--url", &server.base_url, "secret", "get", "API_TOKEN"])
        .output()
        .expect("run secret get");
    assert!(out_get.status.success());
    assert!(String::from_utf8_lossy(&out_get.stdout).contains("name: API_TOKEN"));

    let out_ls = Command::new(rvisor_bin())
        .args([
            "--url",
            &server.base_url,
            "secret",
            "ls",
            "--cursor",
            "p1",
            "--limit",
            "5",
            "--json",
        ])
        .output()
        .expect("run secret ls");
    assert!(out_ls.status.success());
    assert!(String::from_utf8_lossy(&out_ls.stdout).contains("\"next_cursor\":\"p2\""));

    let out_del = Command::new(rvisor_bin())
        .args([
            "--url",
            &server.base_url,
            "secret",
            "delete",
            "API_TOKEN",
            "--json",
        ])
        .output()
        .expect("run secret delete");
    assert!(out_del.status.success());
    assert!(String::from_utf8_lossy(&out_del.stdout).contains("\"deleted\":true"));
}

#[test]
fn cli_billing_usage_and_ledger() {
    let server = MockServer::start(Box::new(|req| {
        match (req.method.as_str(), req.target.as_str()) {
        ("GET", "/v1/billing/usage?start_unix_ms=10&end_unix_ms=20") => (
            200,
            r#"{"tenant_id":"ws-1","period_start_unix_ms":10,"period_end_unix_ms":20,"cpu_ms":100,"memory_mib_ms":200,"gpu_ms":0,"egress_bytes":300,"storage_gib_hours":0.5,"total_cost_micros":500,"credit_balance_micros":1000}"#.into(),
        ),
        ("GET", "/v1/billing/ledger?cursor=c1&limit=2&start_unix_ms=10&end_unix_ms=20") => (
            200,
            r#"{"items":[{"id":"deb-1","job_id":"job-0000000000000001","resource":"cpu","quantity":10,"unit":"s","amount_micros":50,"timestamp_unix_ms":15}],"next_cursor":"c2"}"#.into(),
        ),
        _ => (404, r#"{"error":"not_found","message":"unexpected"}"#.into()),
    }
    }));

    let out_usage = Command::new(rvisor_bin())
        .args([
            "--url",
            &server.base_url,
            "billing",
            "usage",
            "--start-unix-ms",
            "10",
            "--end-unix-ms",
            "20",
            "--json",
        ])
        .output()
        .expect("run billing usage");
    assert!(out_usage.status.success());
    assert!(String::from_utf8_lossy(&out_usage.stdout).contains("\"total_cost_micros\":500"));

    let out_ledger = Command::new(rvisor_bin())
        .args([
            "--url",
            &server.base_url,
            "billing",
            "ledger",
            "--cursor",
            "c1",
            "--limit",
            "2",
            "--start-unix-ms",
            "10",
            "--end-unix-ms",
            "20",
            "--json",
        ])
        .output()
        .expect("run billing ledger");
    assert!(out_ledger.status.success());
    assert!(String::from_utf8_lossy(&out_ledger.stdout).contains("\"id\":\"deb-1\""));
}

#[test]
fn cli_sandbox_create_wave2b_flags() {
    let server = MockServer::start(Box::new(|req| {
        assert_eq!(req.method, "POST");
        assert_eq!(req.target, "/v1/sandboxes");
        (
            201,
            r#"{"job_id":"job-0000000000000007","state":"running","idle_timeout_ms":60000,"auto_pause":true,"auto_resume":true}"#.into(),
        )
    }));

    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &server.base_url,
            "sandbox",
            "create",
            "--image",
            "ubuntu-slim:latest",
            "--idle-timeout-ms",
            "60000",
            "--auto-pause",
            "--auto-resume",
            "--egress-secret",
            "OPENAI_API_KEY:api.openai.com,api.anthropic.com",
            "--env-secret",
            "DB_PASS",
            "--bucket-mount",
            "s3:my-bucket/data:/mnt/data:ro",
        ])
        .output()
        .expect("run sandbox create");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("idle_timeout_ms: 60000"));
    assert!(stdout.contains("auto_pause: true"));
    assert!(stdout.contains("auto_resume: true"));

    let reqs = server.recorded();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].body.contains("\"idle_timeout_ms\":60000"));
    assert!(reqs[0].body.contains("\"auto_pause\":true"));
    assert!(reqs[0].body.contains("\"auto_resume\":true"));
    assert!(reqs[0].body.contains("\"mode\":\"egress\""));
    assert!(reqs[0].body.contains("\"env_secrets\":[\"DB_PASS\"]"));
    assert!(reqs[0].body.contains("\"provider\":\"s3\""));
    assert!(reqs[0].body.contains("\"prefix\":\"data\""));
    assert!(reqs[0].body.contains("\"mount_path\":\"/mnt/data\""));
    assert!(reqs[0].body.contains("\"mode\":\"ro\""));

    // Explicit :VAR override must fail closed instead of silently discarding the override.
    let bad = Command::new(rvisor_bin())
        .args([
            "--url",
            &server.base_url,
            "sandbox",
            "create",
            "--image",
            "ubuntu-slim:latest",
            "--env-secret",
            "DB_PASS:DATABASE_URL",
        ])
        .output()
        .expect("run invalid --env-secret");
    assert!(!bad.status.success());
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("secret `<name>` only"),
        "stderr={}",
        String::from_utf8_lossy(&bad.stderr)
    );
}
