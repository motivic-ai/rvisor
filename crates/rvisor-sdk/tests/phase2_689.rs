#![forbid(unsafe_code)]

//! Phase 2 (`#689`) Rust SDK tests:
//! 1. Monotonic `vN` binary version (`GET /v1/version` + outbound `X-Rvisor-Binary-Version`).
//! 2. Canonical `#794` scheduling constraints (`CreateSandboxRequest` builders, validation,
//!    top-level JSON serialization, and RVRP->HTTP fallback).
//! 3. Direct interactive attach tickets (`POST /v1/sandboxes/<id>/attach-ticket`).

mod common;
use common::parse_json;

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use rvisor_sdk::{
    ApiVersionInfo, AttachKind, AttachTargetKind, AttachTicketRequest, AttachTicketResponse,
    BINARY_VERSION, BINARY_VERSION_TAG, Client, ClientConfig, CreateSandboxRequest, Error,
    GpuRequirement, GuestArch, GuestOs, JobId, JobSchedulingConstraints, ResourceRange,
    X_RVISOR_BINARY_VERSION_HEADER, generate_request_id,
};

const ADMIN_KEY: &str = "rvk_sdk_phase2_689_admin";

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

struct MockServer {
    addr: String,
    recorded: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(
                &RecordedRequest,
            ) -> (
                u16,
                &'static str,
                &'static str,
                Vec<(&'static str, &'static str)>,
                String,
            ) + Send
            + Sync
            + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let recorded_c = Arc::clone(&recorded);
        let stop_c = Arc::clone(&stop);
        let handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let path = parts.next().unwrap_or("").to_owned();

                let mut headers = HashMap::new();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        let key = k.trim().to_ascii_lowercase();
                        let val = v.trim().to_owned();
                        if key == "content-length" {
                            content_len = val.parse().unwrap_or(0);
                        }
                        headers.insert(key, val);
                    }
                }
                let mut body_bytes = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body_bytes);
                }
                let req = RecordedRequest {
                    method,
                    path,
                    headers,
                    body: String::from_utf8_lossy(&body_bytes).into_owned(),
                };
                recorded_c.lock().unwrap().push(req.clone());

                let (status, reason, content_type, extra_hdrs, resp_body) = handler(&req);
                let mut raw = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp_body.len()
                );
                for (k, v) in extra_hdrs {
                    raw.push_str(&format!("{k}: {v}\r\n"));
                }
                raw.push_str("\r\n");
                raw.push_str(&resp_body);
                let _ = stream.write_all(raw.as_bytes());
                let _ = stream.flush();
            }
        });

        Self {
            addr: format!("http://{addr}"),
            recorded,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rvisor-sdk-phase2-{label}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct LiveApi {
    child: Child,
    http: String,
    rpc: Option<String>,
    _dir: TempDir,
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

fn start_live_api(with_rpc: bool) -> Option<LiveApi> {
    let Some(bin) = api_bin() else {
        eprintln!("skipping live test: build `rvisor-infra-api` first");
        return None;
    };
    let dir = TempDir::new("api");
    let mut cmd = Command::new(bin);
    cmd.args(["--listen", "127.0.0.1:0"])
        .arg("--state-dir")
        .arg(dir.0.join("state"))
        .args(["--api-key", ADMIN_KEY, "--ready-timeout-ms", "200"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if with_rpc {
        cmd.args(["--rpc-listen", "127.0.0.1:0"]);
    }
    let mut api = LiveApi {
        child: cmd.spawn().expect("spawn rvisor-infra-api"),
        http: String::new(),
        rpc: None,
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
    let mut rpc = None;
    while http.is_none() || (with_rpc && rpc.is_none()) {
        let line = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("rvisor-infra-api did not report its addresses");
        if let Some(a) = line.strip_prefix("listening=") {
            http = Some(a.to_owned());
        } else if let Some(a) = line.strip_prefix("rpc_listen=") {
            rpc = Some(a.to_owned());
        }
    }
    api.http = format!("http://{}", http.unwrap());
    api.rpc = rpc.map(|a| format!("rvrp://{a}"));
    Some(api)
}

#[test]
fn constraints_builders_validation_and_json_serialization() {
    let req = CreateSandboxRequest::new()
        .with_arch(GuestArch::Aarch64)
        .with_os(GuestOs::Linux)
        .with_cpu_caps(["neon", "sve2"])
        .with_cpu_perf(1.5)
        .with_cpu_class("graviton4")
        .with_gpu(GpuRequirement {
            kind: "h100".into(),
            count: 2,
        })
        .with_region("us-west")
        .with_vcpus(0.25)
        .with_vcpus_limit(1.5)
        .with_ram_mib(512)
        .with_ram_mib_limit(2048)
        .with_disk_mib(20_480)
        .with_sensitive(false);

    req.validate().expect("valid constraints");
    let json = parse_json(&req.to_json_string(generate_request_id()).unwrap()).unwrap();
    assert_eq!(json.get("arch").and_then(|v| v.as_str()), Some("aarch64"));
    assert_eq!(json.get("os").and_then(|v| v.as_str()), Some("linux"));
    assert_eq!(
        json.get("cpu_class").and_then(|v| v.as_str()),
        Some("graviton4")
    );
    assert_eq!(json.get("region").and_then(|v| v.as_str()), Some("us-west"));
    assert_eq!(json.get("ram_mib").and_then(|v| v.as_u64()), Some(512));
    assert_eq!(
        json.get("ram_mib_limit").and_then(|v| v.as_u64()),
        Some(2048)
    );
    assert_eq!(json.get("disk_mib").and_then(|v| v.as_u64()), Some(20_480));
    assert_eq!(json.get("sensitive"), None);
    assert_eq!(json.get("cpu_millis"), None);
    assert_eq!(json.get("memory_mib"), None);
    let gpu = json.get("gpu").and_then(|v| v.as_object()).unwrap();
    assert_eq!(gpu.get("kind").and_then(|v| v.as_str()), Some("h100"));
    assert_eq!(gpu.get("count").and_then(|v| v.as_u64()), Some(2));

    // Sensitive + non-bursting is valid.
    let sensitive_ok = CreateSandboxRequest::new()
        .with_vcpus(0.5)
        .with_ram_mib(512)
        .with_sensitive(true);
    sensitive_ok.validate().expect("sensitive fixed is valid");
    let sensitive_json =
        parse_json(&sensitive_ok.to_json_string(generate_request_id()).unwrap()).unwrap();
    assert_eq!(
        sensitive_json.get("sensitive").and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(sensitive_json.get("vcpus_limit"), None);
    assert_eq!(sensitive_json.get("ram_mib_limit"), None);

    // Sensitive + burst (vcpus or ram) must fail client-side validation.
    let sensitive_vcpu_burst = CreateSandboxRequest::new()
        .with_vcpus(0.25)
        .with_vcpus_limit(1.0)
        .with_sensitive(true);
    assert!(matches!(
        sensitive_vcpu_burst.validate(),
        Err(Error::InvalidInput(_))
    ));

    let sensitive_ram_burst = CreateSandboxRequest::new()
        .with_ram_mib(256)
        .with_ram_mib_limit(512)
        .with_sensitive(true);
    assert!(matches!(
        sensitive_ram_burst.validate(),
        Err(Error::InvalidInput(_))
    ));

    // Invalid bounds & conflicts.
    assert!(matches!(
        CreateSandboxRequest::new().with_vcpus(0.05).validate(),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        CreateSandboxRequest::new().with_vcpus(f32::NAN).validate(),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        CreateSandboxRequest::new()
            .with_vcpus(1.0)
            .with_vcpus_limit(0.5)
            .validate(),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        CreateSandboxRequest::new().with_ram_mib(128).validate(),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        CreateSandboxRequest::new()
            .with_ram_mib(512)
            .with_ram_mib_limit(256)
            .validate(),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        CreateSandboxRequest::new().with_disk_mib(1024).validate(),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        CreateSandboxRequest::new()
            .with_region("US_WEST")
            .validate(),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        CreateSandboxRequest::new()
            .with_cpu_caps(["avx2", "avx2"])
            .validate(),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        CreateSandboxRequest::new().with_cpu_perf(0.0).validate(),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        CreateSandboxRequest::new()
            .with_gpu(GpuRequirement {
                kind: "h100".into(),
                count: 0,
            })
            .validate(),
        Err(Error::InvalidInput(_))
    ));
    // Legacy cpu_millis/memory_mib conflict with constraints.
    assert!(matches!(
        CreateSandboxRequest::new()
            .with_cpu_millis(1000)
            .with_region("us-west")
            .validate(),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        CreateSandboxRequest::new()
            .with_memory_mib(512)
            .with_constraints(JobSchedulingConstraints::default())
            .validate(),
        Err(Error::InvalidInput(_))
    ));
}

#[test]
fn api_version_info_json_and_plaintext_parsing() {
    let val = parse_json(
        r#"{"binary_version":1,"binary_version_tag":"v1","protocol_version":2,"record_version":3}"#,
    )
    .unwrap();
    let info = ApiVersionInfo::from_json_str(&val.to_json_string(), Some("v1".into())).unwrap();
    assert_eq!(info.binary_version, 1);
    assert_eq!(info.binary_version_tag, "v1");
    assert_eq!(info.protocol_version, Some(2));
    assert_eq!(info.record_version, Some(3));
    assert_eq!(info.header_tag.as_deref(), Some("v1"));

    let plain = ApiVersionInfo::from_text("v42\n", Some("v42".into())).unwrap();
    assert_eq!(plain.binary_version, 42);
    assert_eq!(plain.binary_version_tag, "v42");
    assert_eq!(plain.protocol_version, None);

    for bad in ["", "1", "v", "v1a", "version=1"] {
        assert!(
            ApiVersionInfo::from_text(bad, None).is_err(),
            "expected error for `{bad}`"
        );
    }
}

#[test]
fn attach_ticket_json_serialization_and_validation() {
    let srv = MockServer::start(|req| {
        let parsed = parse_json(&req.body).unwrap();
        assert_eq!(parsed.get("kind").and_then(|v| v.as_str()), Some("exec"));
        assert_eq!(parsed.get("offset").and_then(|v| v.as_u64()), Some(128));
        assert_eq!(
            parsed.get("kill_on_close").and_then(|v| v.as_bool()),
            Some(true)
        );
        match req.path.as_str() {
            "/v1/sandboxes/job-0000000000000007/attach-ticket" => (
                200,
                "OK",
                "application/json",
                vec![],
                r#"{
                    "ticket": "ed25519.payload.sig",
                    "target_addr": "127.0.0.1:7443",
                    "target_kind": "edge",
                    "session_id": "0123456789abcdef0123456789abcdef",
                    "expires_at_unix_ms": 1700000030000,
                    "fallback_attach_url": "/v1/sandboxes/job-0000000000000007/attach"
                }"#
                .to_owned(),
            ),
            "/v1/sandboxes/job-0000000000000008/attach-ticket" => (
                200,
                "OK",
                "application/json",
                vec![],
                r#"{
                    "ticket": "tok",
                    "target_addr": "127.0.0.1:7443",
                    "target_kind": "worker",
                    "session_id": "short",
                    "expires_at_unix_ms": 1700000030000,
                    "fallback_attach_url": "/v1/sandboxes/job-0000000000000008/attach"
                }"#
                .to_owned(),
            ),
            _ => (
                200,
                "OK",
                "application/json",
                vec![],
                r#"{
                    "ticket": "tok",
                    "target_addr": "127.0.0.1:7443",
                    "target_kind": "worker",
                    "session_id": "0123456789abcdef0123456789abcdef",
                    "expires_at_unix_ms": 1700000030000,
                    "fallback_attach_url": "/wrong/path"
                }"#
                .to_owned(),
            ),
        }
    });
    let client = Client::connect(srv.base_url()).unwrap();
    let req = AttachTicketRequest {
        kind: AttachKind::Exec,
        offset: 128,
        kill_on_close: true,
    };
    let parsed = client.issue_attach_ticket(JobId::new(0, 7), &req).unwrap();
    assert_eq!(
        parsed,
        AttachTicketResponse {
            ticket: "ed25519.payload.sig".into(),
            target_addr: "127.0.0.1:7443".into(),
            target_kind: AttachTargetKind::Edge,
            session_id: "0123456789abcdef0123456789abcdef".into(),
            expires_at_unix_ms: 1_700_000_030_000,
            fallback_attach_url: "/v1/sandboxes/job-0000000000000007/attach".into(),
        }
    );
    assert!(client.issue_attach_ticket(JobId::new(0, 8), &req).is_err());
    assert!(client.issue_attach_ticket(JobId::new(0, 9), &req).is_err());
}

#[test]
fn mock_http_sends_binary_version_header_and_handles_all_phase2_endpoints() {
    let srv = MockServer::start(|req| {
        match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/version") => (
            200,
            "OK",
            "application/json",
            vec![(X_RVISOR_BINARY_VERSION_HEADER, BINARY_VERSION_TAG)],
            format!(
                r#"{{"binary_version":{BINARY_VERSION},"binary_version_tag":"{BINARY_VERSION_TAG}","protocol_version":1,"record_version":2}}"#
            ),
        ),
        ("POST", "/v1/sandboxes?wait=false") => (
            201,
            "Created",
            "application/json",
            vec![(X_RVISOR_BINARY_VERSION_HEADER, BINARY_VERSION_TAG)],
            r#"{"job_id":"job-0000000000000007","state":"pending","tier":"on-demand"}"#.to_owned(),
        ),
        ("POST", "/v1/sandboxes/job-0000000000000007/attach-ticket") => (
            200,
            "OK",
            "application/json",
            vec![(X_RVISOR_BINARY_VERSION_HEADER, BINARY_VERSION_TAG)],
            r#"{"ticket":"tok-abc","target_addr":"10.0.0.5:7443","target_kind":"worker","session_id":"0123456789abcdef0123456789abcdef","expires_at_unix_ms":1700000030000,"fallback_attach_url":"/v1/sandboxes/job-0000000000000007/attach"}"#.to_owned(),
        ),
        _ => (
            404,
            "Not Found",
            "application/json",
            vec![],
            r#"{"error":"not_found","message":"unknown"}"#.to_owned(),
        ),
    }
    });

    // Configure an unreachable RVRP URL so we also prove constrained creates fall back to HTTP.
    let client = Client::new(
        ClientConfig::new(&srv.addr)
            .with_api_key(ADMIN_KEY)
            .with_rpc_url("rvrp://127.0.0.1:1")
            .with_keep_alive(false),
    )
    .unwrap();

    // 1. GET /v1/version
    let ver = client.version().expect("version");
    assert_eq!(ver.binary_version, BINARY_VERSION);
    assert_eq!(ver.binary_version_tag, BINARY_VERSION_TAG);
    assert_eq!(ver.header_tag.as_deref(), Some(BINARY_VERSION_TAG));

    // 2. POST /v1/sandboxes with #794 constraints (bypasses dead RVRP -> succeeds over HTTP).
    let created = client
        .create_sandbox(
            &CreateSandboxRequest::new()
                .with_wait_ready(false)
                .with_region("eu-west")
                .with_vcpus(0.5)
                .with_vcpus_limit(2.0)
                .with_ram_mib(512)
                .with_disk_mib(10_240)
                .with_arch(GuestArch::X86_64)
                .with_cpu_caps(["avx2"]),
        )
        .expect("create with constraints");
    assert_eq!(created.job_id, JobId::new(0, 7));

    // 3. POST /v1/sandboxes/job-0000000000000007/attach-ticket
    let ticket = client
        .issue_attach_ticket(
            JobId::new(0, 7),
            &AttachTicketRequest {
                kind: AttachKind::Pty,
                offset: 64,
                kill_on_close: true,
            },
        )
        .expect("issue_attach_ticket");
    assert_eq!(ticket.ticket, "tok-abc");
    assert_eq!(ticket.target_kind, AttachTargetKind::Worker);
    assert_eq!(
        ticket.fallback_attach_url,
        "/v1/sandboxes/job-0000000000000007/attach"
    );

    // Verify outbound X-Rvisor-Binary-Version header on every request and payload contents.
    let recorded = srv.recorded.lock().unwrap();
    assert_eq!(recorded.len(), 3);
    for rec in recorded.iter() {
        assert_eq!(
            rec.headers
                .get("x-rvisor-binary-version")
                .map(String::as_str),
            Some(BINARY_VERSION_TAG),
            "missing X-Rvisor-Binary-Version header on {} {}",
            rec.method,
            rec.path
        );
    }
    let create_body = parse_json(&recorded[1].body).unwrap();
    assert_eq!(
        create_body.get("region").and_then(|v| v.as_str()),
        Some("eu-west")
    );
    assert_eq!(
        create_body.get("arch").and_then(|v| v.as_str()),
        Some("x86_64")
    );
    assert_eq!(
        create_body.get("ram_mib").and_then(|v| v.as_u64()),
        Some(512)
    );

    let ticket_body = parse_json(&recorded[2].body).unwrap();
    assert_eq!(
        ticket_body.get("kind").and_then(|v| v.as_str()),
        Some("pty")
    );
    assert_eq!(ticket_body.get("offset").and_then(|v| v.as_u64()), Some(64));
    assert_eq!(
        ticket_body.get("kill_on_close").and_then(|v| v.as_bool()),
        Some(true)
    );
}

#[test]
fn mock_http_version_plaintext_fallback() {
    let srv = MockServer::start(|_req| {
        (
            200,
            "OK",
            "text/plain; charset=utf-8",
            vec![(X_RVISOR_BINARY_VERSION_HEADER, "v1")],
            "v1\n".to_owned(),
        )
    });
    let client = Client::new(ClientConfig::new(&srv.addr).with_keep_alive(false)).unwrap();
    let ver = client.version().expect("plaintext version");
    assert_eq!(ver.binary_version, 1);
    assert_eq!(ver.binary_version_tag, "v1");
    assert_eq!(ver.header_tag.as_deref(), Some("v1"));
}

#[test]
fn live_api_version_constraints_and_attach_ticket() {
    let Some(api) = start_live_api(true) else {
        return;
    };
    let rpc_url = api.rpc.as_deref().expect("rpc_listen");
    let client = Client::new(
        ClientConfig::new(&api.http)
            .with_api_key(ADMIN_KEY)
            .with_rpc_url(rpc_url),
    )
    .unwrap();

    // 1. GET /v1/version
    let ver = client.version().expect("live /v1/version");
    assert_eq!(ver.binary_version, BINARY_VERSION);
    assert_eq!(ver.binary_version_tag, BINARY_VERSION_TAG);
    assert_eq!(ver.header_tag.as_deref(), Some(BINARY_VERSION_TAG));

    // 2. POST /v1/sandboxes with canonical #794 constraints (hybrid HTTP+RVRP client).
    let created = client
        .create_sandbox(
            &CreateSandboxRequest::new()
                .with_wait_ready(false)
                .with_region("us-west")
                .with_arch(GuestArch::X86_64)
                .with_cpu_caps(["avx2"])
                .with_vcpus(0.5)
                .with_ram_mib(512)
                .with_disk_mib(10_240)
                .with_sensitive(true),
        )
        .expect("create constrained sandbox");
    assert_eq!(created.state, "pending");

    // 3. Invalid constraints rejected client-side before hitting server.
    let bad = CreateSandboxRequest::new()
        .with_wait_ready(false)
        .with_vcpus(0.25)
        .with_vcpus_limit(1.0)
        .with_sensitive(true);
    assert!(matches!(
        client.create_sandbox(&bad),
        Err(Error::InvalidInput(_))
    ));

    // 4. POST /v1/sandboxes/<id>/attach-ticket on unconfigured server -> 501 NotImplemented.
    let err = client
        .issue_attach_ticket(
            created.job_id,
            &AttachTicketRequest {
                kind: AttachKind::Pty,
                offset: 0,
                kill_on_close: false,
            },
        )
        .expect_err("unconfigured attach-ticket issuer must return 501");
    assert!(
        matches!(err, Error::NotImplemented { .. }),
        "expected NotImplemented (501), got {err:?}"
    );
    let _ = ResourceRange::fixed(125u32);
}
