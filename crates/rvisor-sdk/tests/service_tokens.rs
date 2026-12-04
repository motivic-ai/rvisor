#![forbid(unsafe_code)]

//! Unit (mock HTTP) and live (`rvisor-infra-api`) tests for service bearer tokens
//! (`/v1/services/<service_id>/tokens[/{token_id}]`, `/v1/service-tokens[/{token_id}]`)
//! and ingress `auth_mode` (`public` | `bearer_token`).

mod common;
use common::parse_json;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use rvisor_sdk::{
    Client, ClientConfig, CreateTenantRequest, Error, IngressLookupResponse, IngressRouteRecord,
    IssuedServiceToken, JobId, RevokedServiceToken, ServiceAuthMode, ServiceTokenList,
    ServiceTokenMetadata, ServiceTokenScope, UpsertIngressRouteRequest,
};

// ---------------------------------------------------------------------------
// Minimal single-use / multi-request mock HTTP server
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct CapturedRequest {
    method: String,
    target: String,
    body: String,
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
                let mut body_bytes = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body_bytes);
                }
                let req = CapturedRequest {
                    method,
                    target,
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
fn service_auth_mode_and_token_types_roundtrip_and_redaction() {
    assert_eq!(ServiceAuthMode::Public.as_str(), "public");
    assert_eq!(ServiceAuthMode::BearerToken.as_str(), "bearer_token");
    assert_eq!(
        "public".parse::<ServiceAuthMode>().unwrap(),
        ServiceAuthMode::Public
    );
    assert_eq!(
        "bearer_token".parse::<ServiceAuthMode>().unwrap(),
        ServiceAuthMode::BearerToken
    );
    assert_eq!(ServiceAuthMode::Public.to_string(), "public");
    assert_eq!(ServiceAuthMode::BearerToken.to_string(), "bearer_token");
    assert!(matches!(
        "invalid".parse::<ServiceAuthMode>().unwrap_err(),
        Error::InvalidInput(_)
    ));

    // UpsertIngressRouteRequest with auth_mode (single_job & replica_pool)
    let single =
        UpsertIngressRouteRequest::single_job("web.apps.rvisor.local", JobId::new(0, 7), 8080)
            .with_auth_mode(ServiceAuthMode::Public);
    let single_json = parse_json(&single.to_json_string().unwrap()).unwrap();
    let single_target = single_json
        .as_object()
        .unwrap()
        .get("target")
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(
        single_target.get("kind").and_then(|v| v.as_str()),
        Some("single_job")
    );
    assert_eq!(
        single_target.get("auth_mode").and_then(|v| v.as_str()),
        Some("public")
    );

    let pool = UpsertIngressRouteRequest::replica_pool("api.apps.rvisor.local", "svc-api")
        .with_auth_mode(ServiceAuthMode::BearerToken);
    let pool_json = parse_json(&pool.to_json_string().unwrap()).unwrap();
    let pool_target = pool_json
        .as_object()
        .unwrap()
        .get("target")
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(
        pool_target.get("kind").and_then(|v| v.as_str()),
        Some("replica_pool")
    );
    assert_eq!(
        pool_target.get("service_id").and_then(|v| v.as_str()),
        Some("svc-api")
    );
    assert_eq!(
        pool_target.get("auth_mode").and_then(|v| v.as_str()),
        Some("bearer_token")
    );

    // IngressRouteRecord & IngressLookupResponse auth_mode roundtrip
    let route = IngressRouteRecord {
        hostname: "api.apps.rvisor.local".into(),
        tenant_id: 5,
        domain_kind: "platform_wildcard".into(),
        exposure_mode: "shared_proxy".into(),
        target_kind: "replica_pool".into(),
        job_id: None,
        service_id: Some("svc-api".into()),
        network_id: 5,
        port: None,
        tls_mode: None,
        auth_mode: Some(ServiceAuthMode::BearerToken),
        cert_id: Some(1),
        directory_version: 2,
        updated_at_unix_ms: 1234,
    };
    assert_eq!(
        IngressRouteRecord::from_json_str(&route.to_json_string()).unwrap(),
        route
    );

    let lookup_val = parse_json(
        r#"{"routable":true,"hostname":"api.apps.rvisor.local","directory_version":2,"tenant_id":5,"domain_kind":"platform_wildcard","exposure_mode":"shared_proxy","target":{"kind":"replica_pool","service_id":"svc-api","auth_mode":"bearer_token"},"cert_id":1,"ownership_state":"platform_wildcard"}"#,
    )
    .unwrap();
    let lookup = IngressLookupResponse::from_json_str(&lookup_val.to_json_string()).unwrap();
    assert_eq!(lookup.service_id.as_deref(), Some("svc-api"));
    assert_eq!(lookup.auth_mode, Some(ServiceAuthMode::BearerToken));
    assert_eq!(
        IngressLookupResponse::from_json_str(&lookup.to_json_string()).unwrap(),
        lookup
    );

    // ServiceTokenMetadata & IssuedServiceToken roundtrip + Debug redaction
    let meta = ServiceTokenMetadata {
        token_id: "tok123".into(),
        tenant_id: 42,
        scope: ServiceTokenScope::Service("svc-api".into()),
        label: "ci".into(),
        created_at_unix_ms: 1_700_000_000_000,
    };
    assert_eq!(
        ServiceTokenMetadata::from_json_str(&meta.to_json_string()).unwrap(),
        meta
    );

    let issued = IssuedServiceToken {
        metadata: meta.clone(),
        token: "rvst_tok123.supersecretvalue".into(),
    };
    assert_eq!(
        IssuedServiceToken::from_json_str(&issued.to_json_string()).unwrap(),
        issued
    );
    let dbg = format!("{issued:?}");
    assert!(!dbg.contains("rvst_tok123.supersecretvalue"));
    assert!(dbg.contains("[REDACTED]"));

    let list = ServiceTokenList {
        tenant_id: 42,
        tokens: vec![meta],
    };
    assert_eq!(
        ServiceTokenList::from_json_str(&list.to_json_string()).unwrap(),
        list
    );

    let revoked = RevokedServiceToken {
        revoked: true,
        token_id: "tok123".into(),
    };
    assert_eq!(
        RevokedServiceToken::from_json_str(&revoked.to_json_string()).unwrap(),
        revoked
    );
}

#[test]
fn mock_server_all_six_service_token_endpoints_and_validation() {
    let srv = MockServer::start(|req| {
        match (req.method.as_str(), req.target.as_str()) {
        ("POST", "/v1/services/svc-1/tokens?tenant_id=7") => (
            201,
            "Created",
            r#"{"token_id":"t-svc","tenant_id":7,"scope":"service","service_id":"svc-1","label":"ci","created_at_unix_ms":100,"token":"rvst_t-svc.secret1"}"#.into(),
        ),
        ("GET", "/v1/services/svc-1/tokens?tenant_id=7") => (
            200,
            "OK",
            r#"{"tenant_id":7,"tokens":[{"token_id":"t-svc","tenant_id":7,"scope":"service","service_id":"svc-1","label":"ci","created_at_unix_ms":100}]}"#.into(),
        ),
        ("DELETE", "/v1/services/svc-1/tokens/t-svc?tenant_id=7") => (
            200,
            "OK",
            r#"{"revoked":true,"token_id":"t-svc"}"#.into(),
        ),
        ("POST", "/v1/service-tokens") => (
            201,
            "Created",
            r#"{"token_id":"t-ws","tenant_id":1,"scope":"workspace","label":"","created_at_unix_ms":200,"token":"rvst_t-ws.secret2"}"#.into(),
        ),
        ("GET", "/v1/service-tokens?tenant_id=9") => (
            200,
            "OK",
            r#"{"tenant_id":9,"tokens":[{"token_id":"t-ws","tenant_id":9,"scope":"workspace","label":"ops","created_at_unix_ms":200}]}"#.into(),
        ),
        ("DELETE", "/v1/service-tokens/t-ws?tenant_id=9") => (
            200,
            "OK",
            r#"{"revoked":true,"token_id":"t-ws"}"#.into(),
        ),
        _ => (
            404,
            "Not Found",
            r#"{"error":"not_found","message":"unexpected request"}"#.into(),
        ),
    }
    });

    let client = Client::new(ClientConfig::new(srv.url())).unwrap();

    // Service-scoped issue/list/revoke with tenant_id and label
    let issued_svc = client
        .admin()
        .issue_service_token("svc-1", Some("ci"), Some(7))
        .unwrap();
    assert_eq!(issued_svc.metadata.token_id, "t-svc");
    assert_eq!(
        issued_svc.metadata.scope,
        ServiceTokenScope::Service("svc-1".into())
    );
    assert_eq!(issued_svc.token, "rvst_t-svc.secret1");

    let listed_svc = client
        .admin()
        .list_service_tokens("svc-1", Some(7))
        .unwrap();
    assert_eq!(listed_svc.tenant_id, 7);
    assert_eq!(listed_svc.tokens.len(), 1);

    let revoked_svc = client
        .admin()
        .revoke_service_token("svc-1", "t-svc", Some(7))
        .unwrap();
    assert!(revoked_svc.revoked);
    assert_eq!(revoked_svc.token_id, "t-svc");

    // Workspace-scoped issue (no label, no tenant_id), list (with tenant_id), revoke (with tenant_id)
    let issued_ws = client
        .admin()
        .issue_workspace_service_token(None, None)
        .unwrap();
    assert_eq!(issued_ws.metadata.scope, ServiceTokenScope::Workspace);
    assert_eq!(issued_ws.token, "rvst_t-ws.secret2");

    let listed_ws = client
        .admin()
        .list_workspace_service_tokens(Some(9))
        .unwrap();
    assert_eq!(listed_ws.tenant_id, 9);
    assert_eq!(listed_ws.tokens.len(), 1);

    let revoked_ws = client
        .admin()
        .revoke_workspace_service_token("t-ws", Some(9))
        .unwrap();
    assert!(revoked_ws.revoked);
    assert_eq!(revoked_ws.token_id, "t-ws");

    // Verify captured request bodies
    let reqs = srv.requests();
    assert_eq!(reqs.len(), 6);
    assert_eq!(reqs[0].body, r#"{"label":"ci"}"#);
    assert_eq!(reqs[3].body, r#"{}"#);

    // Client-side validation errors (no HTTP calls made)
    assert!(matches!(
        client.admin().issue_service_token("../bad", None, None),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.admin().issue_service_token("", None, None),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.admin().list_service_tokens("svc-1", Some(0)),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.admin().revoke_service_token("svc-1", "bad/id", None),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.admin().issue_workspace_service_token(None, Some(0)),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.admin().list_workspace_service_tokens(Some(0)),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client
            .admin()
            .revoke_workspace_service_token("bad?id", None),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client
            .admin()
            .revoke_workspace_service_token("tok", Some(0)),
        Err(Error::InvalidInput(_))
    ));
    assert_eq!(srv.requests().len(), 6);
}

// ---------------------------------------------------------------------------
// Live rvisor-infra-api integration test
// ---------------------------------------------------------------------------

const ADMIN_KEY: &str = "rvk_sdk_service_tokens_admin";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rvisor-sdk-svctok-{label}-{}-{}",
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
    let dir = TempDir::new("live");
    let mut cmd = Command::new(bin);
    cmd.args(["--listen", "127.0.0.1:0"])
        .arg("--state-dir")
        .arg(dir.0.join("state"))
        .args(["--api-key", ADMIN_KEY, "--ready-timeout-ms", "200"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut api = LiveApi {
        child: cmd.spawn().expect("spawn rvisor-infra-api"),
        http: String::new(),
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
    while http.is_none() {
        let line = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("rvisor-infra-api did not report its listening address");
        if let Some(a) = line.strip_prefix("listening=") {
            http = Some(a.to_owned());
        }
    }
    api.http = format!("http://{}", http.unwrap());
    Some(api)
}

#[test]
fn live_api_service_tokens_and_ingress_auth_mode() {
    let Some(api) = start_live_api() else {
        return;
    };

    let admin = Client::new(ClientConfig::new(&api.http).with_api_key(ADMIN_KEY)).unwrap();

    // 1. Create a tenant with an API key.
    let mut treq = CreateTenantRequest::new(42);
    treq.name = Some("acme".into());
    treq.issue_key = true;
    let tenant = admin.admin().create_tenant(&treq).expect("create tenant");
    let tenant_key = tenant.api_key.clone().expect("tenant api_key");
    let tenant_client = Client::new(ClientConfig::new(&api.http).with_api_key(tenant_key)).unwrap();

    // 2. Create replica_pool ingress routes with auth_mode=bearer_token and auth_mode=public.
    let bearer_req = UpsertIngressRouteRequest::replica_pool("svc-a.apps.rvisor.local", "svc-a")
        .with_auth_mode(ServiceAuthMode::BearerToken);
    let bearer_route = tenant_client
        .admin()
        .upsert_ingress_route(&bearer_req)
        .expect("upsert bearer_token route");
    assert_eq!(bearer_route.service_id.as_deref(), Some("svc-a"));
    assert_eq!(bearer_route.auth_mode, Some(ServiceAuthMode::BearerToken));

    let public_req =
        UpsertIngressRouteRequest::replica_pool("svc-pub.apps.rvisor.local", "svc-pub")
            .with_auth_mode(ServiceAuthMode::Public);
    let public_route = tenant_client
        .admin()
        .upsert_ingress_route(&public_req)
        .expect("upsert public route");
    assert_eq!(public_route.service_id.as_deref(), Some("svc-pub"));
    assert_eq!(public_route.auth_mode, Some(ServiceAuthMode::Public));

    // Verify ingress lookup exposes auth_mode for replica_pool.
    let lookup = admin
        .admin()
        .lookup_ingress("svc-a.apps.rvisor.local")
        .expect("lookup svc-a");
    assert!(lookup.routable);
    assert_eq!(lookup.service_id.as_deref(), Some("svc-a"));
    assert_eq!(lookup.auth_mode, Some(ServiceAuthMode::BearerToken));

    // 3. Issue service token as tenant key, and a second one as admin with tenant_id.
    let t_svc1 = tenant_client
        .admin()
        .issue_service_token("svc-a", Some("tenant-ci"), None)
        .expect("tenant issue service token");
    assert!(t_svc1.token.starts_with("rvst_"));
    assert_eq!(t_svc1.metadata.tenant_id, 42);
    assert_eq!(
        t_svc1.metadata.scope,
        ServiceTokenScope::Service("svc-a".into())
    );
    assert_eq!(t_svc1.metadata.label, "tenant-ci");

    let t_svc2 = admin
        .admin()
        .issue_service_token("svc-a", Some("admin-mint"), Some(42))
        .expect("admin issue service token");
    assert_eq!(t_svc2.metadata.tenant_id, 42);
    assert_ne!(t_svc1.metadata.token_id, t_svc2.metadata.token_id);

    // 4. List service tokens (both as tenant and as admin).
    let svc_list = tenant_client
        .admin()
        .list_service_tokens("svc-a", None)
        .expect("tenant list service tokens");
    assert_eq!(svc_list.tenant_id, 42);
    assert_eq!(svc_list.tokens.len(), 2);

    let svc_list_admin = admin
        .admin()
        .list_service_tokens("svc-a", Some(42))
        .expect("admin list service tokens");
    assert_eq!(svc_list_admin.tokens.len(), 2);

    // 5. Issue workspace tokens (as tenant key and as admin with tenant_id).
    let t_ws1 = tenant_client
        .admin()
        .issue_workspace_service_token(Some("ws-1"), None)
        .expect("tenant issue workspace token");
    assert_eq!(t_ws1.metadata.tenant_id, 42);
    assert_eq!(t_ws1.metadata.scope, ServiceTokenScope::Workspace);

    let t_ws2 = admin
        .admin()
        .issue_workspace_service_token(Some("ws-admin"), Some(42))
        .expect("admin issue workspace token");
    assert_eq!(t_ws2.metadata.tenant_id, 42);
    assert_eq!(t_ws2.metadata.scope, ServiceTokenScope::Workspace);

    let ws_list = tenant_client
        .admin()
        .list_workspace_service_tokens(None)
        .expect("list workspace tokens");
    assert_eq!(ws_list.tenant_id, 42);
    assert_eq!(ws_list.tokens.len(), 2);

    // 6. Revoke service token and workspace token, confirm double-revoke returns 404.
    let rev_svc = tenant_client
        .admin()
        .revoke_service_token("svc-a", &t_svc1.metadata.token_id, None)
        .expect("revoke service token");
    assert!(rev_svc.revoked);
    assert_eq!(rev_svc.token_id, t_svc1.metadata.token_id);

    let err_svc = tenant_client
        .admin()
        .revoke_service_token("svc-a", &t_svc1.metadata.token_id, None)
        .unwrap_err();
    assert!(
        matches!(err_svc, Error::NotFound { .. }),
        "expected NotFound (404) on double-revoke, got {err_svc:?}"
    );

    let rev_ws = admin
        .admin()
        .revoke_workspace_service_token(&t_ws2.metadata.token_id, Some(42))
        .expect("admin revoke workspace token");
    assert!(rev_ws.revoked);
    assert_eq!(rev_ws.token_id, t_ws2.metadata.token_id);

    let err_ws = admin
        .admin()
        .revoke_workspace_service_token(&t_ws2.metadata.token_id, Some(42))
        .unwrap_err();
    assert!(
        matches!(err_ws, Error::NotFound { .. }),
        "expected NotFound (404) on workspace double-revoke, got {err_ws:?}"
    );

    // Remaining lists have 1 token each.
    assert_eq!(
        tenant_client
            .admin()
            .list_service_tokens("svc-a", None)
            .unwrap()
            .tokens
            .len(),
        1
    );
    assert_eq!(
        tenant_client
            .admin()
            .list_workspace_service_tokens(None)
            .unwrap()
            .tokens
            .len(),
        1
    );
}
