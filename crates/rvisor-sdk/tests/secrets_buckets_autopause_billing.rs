#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_sdk::{
    BillingLedgerQuery, BillingUsageQuery, BucketMountMode, Client, ClientConfig, CloudBucketMount,
    CreateSandboxRequest, ExecRequest, JobId, ListSecretsQuery, PutSecretRequest, Sandbox,
    SecretMount, SecretSubstitutionScope,
};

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
                                409 => "Conflict",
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

    fn client(&self) -> Client {
        let cfg = ClientConfig::new(self.base_url.clone())
            .with_keep_alive(false)
            .with_request_timeout(Duration::from_secs(5));
        Client::new(cfg).expect("build client")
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
fn secrets_crud_round_trip() {
    let server = MockServer::start(Box::new(|req| {
        match (req.method.as_str(), req.target.as_str()) {
        ("PUT", "/v1/secrets/OPENAI_API_KEY") => (
            200,
            r#"{"name":"OPENAI_API_KEY","version":1,"description":"prod","allowed_hosts":["api.openai.com"],"created_unix_ms":1000,"updated_unix_ms":1000}"#.into(),
        ),
        ("GET", "/v1/secrets/OPENAI_API_KEY") => (
            200,
            r#"{"name":"OPENAI_API_KEY","version":1,"description":"prod","allowed_hosts":["api.openai.com"],"created_unix_ms":1000,"updated_unix_ms":1000}"#.into(),
        ),
        ("GET", "/v1/secrets?cursor=c1&limit=10") => (
            200,
            r#"{"items":[{"name":"OPENAI_API_KEY","version":1,"created_unix_ms":1000,"updated_unix_ms":1000}],"next_cursor":"c2"}"#.into(),
        ),
        ("DELETE", "/v1/secrets/OPENAI_API_KEY") => (
            200,
            r#"{"deleted":true,"id":"OPENAI_API_KEY"}"#.into(),
        ),
        _ => (404, r#"{"error":"not_found","message":"unexpected"}"#.into()),
    }
    }));
    let client = server.client();

    let put_req = PutSecretRequest::new("sk-top-secret")
        .with_description("prod")
        .with_allowed_hosts(["api.openai.com"]);
    assert!(!format!("{put_req:?}").contains("sk-top-secret"));

    let meta = client.put_secret("OPENAI_API_KEY", &put_req).unwrap();
    assert_eq!(meta.name, "OPENAI_API_KEY");
    assert_eq!(meta.version, 1);

    let got = client.get_secret("OPENAI_API_KEY").unwrap();
    assert_eq!(got, meta);

    let list = client
        .list_secrets(&ListSecretsQuery::new().with_cursor("c1").with_limit(10))
        .unwrap();
    assert_eq!(list.items.len(), 1);
    assert_eq!(list.next_cursor.as_deref(), Some("c2"));

    let del = client.delete_secret("OPENAI_API_KEY").unwrap();
    assert!(del.deleted);
    assert_eq!(del.id, "OPENAI_API_KEY");

    let recorded = server.recorded();
    assert_eq!(recorded.len(), 4);
    assert!(recorded[0].body.contains("\"value\":\"sk-top-secret\""));
}

#[test]
fn create_sandbox_serializes_wave2b_fields_and_parses_autopause_info() {
    let job_id = JobId::new(0, 42);
    let job_id_str = job_id.to_string();
    let server = MockServer::start(Box::new(move |req| {
        assert_eq!(req.method, "POST");
        assert_eq!(req.target, "/v1/sandboxes");
        assert!(req.body.contains("\"idle_timeout_ms\":300000"));
        assert!(req.body.contains("\"auto_pause\":true"));
        assert!(req.body.contains("\"auto_resume\":true"));
        assert!(req.body.contains("\"mode\":\"egress\""));
        assert!(req.body.contains("\"scope\":\"headers\""));
        assert!(req.body.contains("\"env_secrets\":[\"DB_PASS\"]"));
        assert!(req.body.contains("\"provider\":\"s3\""));
        assert!(req.body.contains("\"mount_path\":\"/mnt/data\""));
        assert!(req.body.contains("\"mode\":\"ro\""));
        (
            201,
            format!(
                r#"{{"job_id":"{job_id_str}","state":"running","idle_timeout_ms":300000,"auto_pause":true,"auto_resume":true}}"#
            ),
        )
    }));
    let client = server.client();

    let req = CreateSandboxRequest::new()
        .with_image("python:3.12-slim")
        .with_idle_timeout_ms(300_000)
        .with_auto_pause(true)
        .with_auto_resume(true)
        .with_egress_secret(
            SecretMount::egress_proxy("OPENAI_API_KEY", ["api.openai.com"])
                .with_scope(SecretSubstitutionScope::Headers),
        )
        .with_env_secret("DB_PASS")
        .with_bucket_mount(
            CloudBucketMount::s3("datasets", "/mnt/data")
                .with_prefix("v1")
                .with_mode(BucketMountMode::Ro),
        );
    let info = client.create_sandbox(&req).unwrap();
    assert_eq!(info.job_id, job_id);
    assert_eq!(info.idle_timeout_ms, Some(300_000));
    assert_eq!(info.auto_pause, Some(true));
    assert_eq!(info.auto_resume, Some(true));
}

#[test]
fn sandbox_auto_resume_is_transparent_and_strictly_single_shot() {
    let job_id = JobId::new(0, 99);
    let job_id_str = job_id.to_string();
    let exec_calls = Arc::new(Mutex::new(0u32));
    let exec_calls_bg = Arc::clone(&exec_calls);
    let jid_bg = job_id_str.clone();
    let server = MockServer::start(Box::new(move |req| {
        if req.method == "GET" && req.target == format!("/v1/sandboxes/{jid_bg}") {
            return (
                200,
                format!(r#"{{"job_id":"{jid_bg}","state":"stopped","auto_resume":true}}"#),
            );
        }
        if req.method == "POST" && req.target == format!("/v1/sandboxes/{jid_bg}/resume") {
            return (
                200,
                format!(r#"{{"job_id":"{jid_bg}","state":"running","auto_resume":true}}"#),
            );
        }
        if req.method == "POST" && req.target == format!("/v1/sandboxes/{jid_bg}/exec") {
            let mut n = exec_calls_bg.lock().unwrap();
            *n += 1;
            if *n == 1 {
                return (
                    409,
                    r#"{"error":"sandbox_stopped","message":"sandbox is paused"}"#.into(),
                );
            }
            if *n == 2 {
                return (
                    200,
                    r#"{"exit_code":0,"stdout":"ok\n","stderr":"","timed_out":false,"duration_ms":4}"#.into(),
                );
            }
            return (
                409,
                r#"{"error":"sandbox_paused","message":"still paused"}"#.into(),
            );
        }
        (
            404,
            r#"{"error":"not_found","message":"unexpected"}"#.into(),
        )
    }));
    let client = server.client();

    // 1. from_id resumes once when server reports stopped.
    let sb = Sandbox::from_id(&client, job_id, true).unwrap();
    assert!(sb.auto_resume());

    // 2. exec hits 409 once -> resumes once -> retries exec once -> succeeds.
    let res = sb.exec(&ExecRequest::new(["echo", "ok"])).unwrap();
    assert_eq!(res.exit_code, 0);
    assert_eq!(res.stdout, "ok\n");

    // 3. If both initial and retried exec return 409, single-shot does NOT loop.
    let err = sb.exec(&ExecRequest::new(["echo", "fail"])).unwrap_err();
    assert!(err.is_sandbox_not_running());

    let resumes = server
        .recorded()
        .into_iter()
        .filter(|r| r.target.ends_with("/resume"))
        .count();
    // 1 from from_id + 1 from first exec + 1 from second exec (strictly single-shot) = 3
    assert_eq!(resumes, 3);
}

#[test]
fn billing_usage_and_ledger_round_trip() {
    let server = MockServer::start(Box::new(|req| {
        match (req.method.as_str(), req.target.as_str()) {
        ("GET", "/v1/billing/usage?start_unix_ms=1000&end_unix_ms=2000") => (
            200,
            r#"{"tenant_id":"ws-1","period_start_unix_ms":1000,"period_end_unix_ms":2000,"cpu_ms":500,"memory_mib_ms":1024,"gpu_ms":0,"egress_bytes":2048,"storage_gib_hours":1.25,"total_cost_micros":9900,"credit_balance_micros":50000}"#.into(),
        ),
        ("GET", "/v1/billing/ledger?cursor=c0&limit=5&start_unix_ms=1000&end_unix_ms=2000") => (
            200,
            r#"{"items":[{"id":"deb-1","job_id":"job-0000000000000001","resource":"cpu","quantity":1.5,"unit":"vcpu-s","amount_micros":150,"timestamp_unix_ms":1500}],"next_cursor":"c1"}"#.into(),
        ),
        _ => (404, r#"{"error":"not_found","message":"unexpected"}"#.into()),
    }
    }));
    let client = server.client();

    let usage = client
        .billing_usage(
            &BillingUsageQuery::new()
                .with_start_unix_ms(1000)
                .with_end_unix_ms(2000),
        )
        .unwrap();
    assert_eq!(usage.tenant_id, "ws-1");
    assert_eq!(usage.total_cost_micros, 9900);
    assert_eq!(usage.credit_balance_micros, Some(50_000));

    let ledger = client
        .billing_ledger(
            &BillingLedgerQuery::new()
                .with_cursor("c0")
                .with_limit(5)
                .with_start_unix_ms(1000)
                .with_end_unix_ms(2000),
        )
        .unwrap();
    assert_eq!(ledger.items.len(), 1);
    assert_eq!(ledger.items[0].id, "deb-1");
    assert_eq!(ledger.next_cursor.as_deref(), Some("c1"));
}
