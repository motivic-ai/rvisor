#![forbid(unsafe_code)]

//! Live cross-process test (issue 278): a real `rvisor-infra-api` binary issues and revokes
//! service tokens and owns custom-domain state; a `ServiceRouter` fed by `ServiceAuthFeed`
//! (`GET /internal/v1/ingress/service-auth`) and `ApiIngressDirectory` (`/internal/v1/ingress/lookup`)
//! enforces both. Also signs a TLS 1.3 `CertificateVerify` payload with `ecdsa_p384_sha384`
//! through `HttpRemoteSignBackend` and checks it with `ring`.
//!
//! Shared-machine isolation: `127.0.0.1:0` only, a unique temp dir per run, and the spawned
//! API process is killed and reaped by an RAII guard.

#[path = "support/temp_dir.rs"]
mod temp_dir;

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use temp_dir::TempDir;

use ring::rand::SystemRandom;
use ring::signature::{
    ECDSA_P384_SHA384_ASN1, ECDSA_P384_SHA384_ASN1_SIGNING, EcdsaKeyPair, KeyPair,
    UnparsedPublicKey,
};
use rvisor_infra_edge::api_client::{
    ApiClientConfig, ApiIngressDirectory, ApiIngressDirectoryConfig, HttpRemoteSignBackend,
    RemoteSignBackend, RemoteSignScheme, ServiceAuthFeed, ServiceAuthFeedConfig, SignRequest,
    base64_encode, build_tls13_server_cert_verify_payload,
};
use rvisor_infra_edge::proxy_tier::{BalancingPolicy, IngressDirectory, ServicePool};
use rvisor_infra_edge::service_router::{ServiceRouter, ServiceRouterConfig};
use rvisor_protocol::JobId;

const ADMIN: &str = "edge-svc-auth-admin-01";
const SIGNER: &str = "edge-svc-auth-signer-02";
const APPS: &str = "apps.rvisor.local";
const WEB_HOST: &str = "web.apps.rvisor.local";
const SHOP_HOST: &str = "shop.tenant-ten.example";
const MAX_AGE: Duration = Duration::from_millis(5_000);
const POLL: Duration = Duration::from_millis(500);

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn api_binary() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"));
    let release = std::env::current_exe()
        .expect("current_exe")
        .ancestors()
        .any(|p| p.file_name().and_then(|n| n.to_str()) == Some("release"));
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(root).args([
        "build",
        "--quiet",
        "-p",
        "rvisor-infra-api",
        "--bin",
        "rvisor-infra-api",
    ]);
    if release {
        cmd.arg("--release");
    }
    assert!(cmd.status().expect("cargo build").success());
    target
        .join(if release { "release" } else { "debug" })
        .join(format!("rvisor-infra-api{}", std::env::consts::EXE_SUFFIX))
}

fn start_api(tmp: &TempDir) -> (ChildGuard, SocketAddr, SocketAddr) {
    let addr_file = tmp.0.join("api.addr");
    let internal_addr_file = tmp.0.join("api.internal.addr");
    let child = Command::new(api_binary())
        .args([
            "--listen",
            "127.0.0.1:0",
            "--internal-listen",
            "127.0.0.1:0",
            "--state-dir",
        ])
        .arg(tmp.0.join("state"))
        .arg("--addr-file")
        .arg(&addr_file)
        .arg("--internal-addr-file")
        .arg(&internal_addr_file)
        .args(["--api-key", ADMIN, "--ingress-signer-token", SIGNER])
        .args(["--apps-domain", APPS])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rvisor-infra-api");
    let mut guard = ChildGuard(Some(child));
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(s) = fs::read_to_string(&addr_file)
            && let Ok(a) = s.trim().parse()
            && let Ok(si) = fs::read_to_string(&internal_addr_file)
            && let Ok(ai) = si.trim().parse()
        {
            return (guard, a, ai);
        }
        if let Some(status) = guard.0.as_mut().and_then(|c| c.try_wait().ok().flatten()) {
            panic!("rvisor-infra-api exited early: {status}");
        }
        assert!(
            Instant::now() < deadline,
            "rvisor-infra-api never wrote its address"
        );
        thread::sleep(Duration::from_millis(15));
    }
}

struct Resp {
    status: u16,
    body: String,
}

fn http(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Resp {
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        req.push_str(&format!("Host: {addr}\r\n"));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!(
        "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    ));
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("bad response: {text}"));
    Resp {
        status,
        body: body.to_owned(),
    }
}

fn json_str(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = body.find(&needle)? + needle.len();
    Some(body[start..start + body[start..].find('"')?].to_owned())
}

/// Plain HTTP/1.1 replica answering `200 ok` to everything, counting requests.
struct Replica {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    /// Requests that arrived carrying an `Authorization` header.
    saw_authorization: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Replica {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let saw_authorization = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (h, a, st) = (
            Arc::clone(&hits),
            Arc::clone(&saw_authorization),
            Arc::clone(&stop),
        );
        let thread = thread::spawn(move || {
            while !st.load(Ordering::Acquire) {
                let Ok((mut c, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(2));
                    continue;
                };
                c.set_nonblocking(false).unwrap();
                c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut buf = Vec::new();
                let mut b = [0u8; 1];
                while !buf.ends_with(b"\r\n\r\n") && c.read(&mut b).ok() == Some(1) {
                    buf.push(b[0]);
                }
                h.fetch_add(1, Ordering::AcqRel);
                if String::from_utf8_lossy(&buf)
                    .to_ascii_lowercase()
                    .contains("\r\nauthorization:")
                {
                    a.fetch_add(1, Ordering::AcqRel);
                }
                let _ = c.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
        });
        Self {
            addr,
            hits,
            saw_authorization,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Replica {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn until(limit: Duration, what: &str, mut pred: impl FnMut() -> bool) -> Duration {
    let start = Instant::now();
    while !pred() {
        assert!(start.elapsed() < limit, "{what}: not within {limit:?}");
        thread::sleep(Duration::from_millis(20));
    }
    start.elapsed()
}

#[test]
fn live_api_tokens_and_domains_drive_the_service_router() {
    let tmp = TempDir::new();
    let (_api_guard, api, internal_api) = start_api(&tmp);
    let admin = format!("Bearer {ADMIN}");
    let admin_h = [("Authorization", admin.as_str())];

    let r = http(
        internal_api,
        "POST",
        "/internal/v1/tenants",
        &admin_h,
        r#"{"tenant_id":10,"name":"svc-auth-live","issue_key":true}"#,
    );
    assert_eq!(r.status, 201, "create tenant: {}", r.body);
    let tenant = format!("Bearer {}", json_str(&r.body, "api_key").unwrap());
    let tenant_h = [("Authorization", tenant.as_str())];

    let replica = Replica::start();
    let route = |host: &str, service: &str, mode: &str| {
        let auth = if mode.is_empty() {
            String::new()
        } else {
            format!(r#","auth":"{mode}""#)
        };
        // The router keeps its own pool; the route only names the service and its auth mode.
        let body = format!(
            r#"{{"hostname":"{host}","target":{{"kind":"replica_pool","service_id":"{service}"{auth}}}}}"#
        );
        let r = http(api, "POST", "/v1/ingress/routes", &tenant_h, &body);
        assert_eq!(r.status, 201, "route {host}: {}", r.body);
    };
    // Declared without `auth`: the API's default (a token is required) applies.
    route(WEB_HOST, "web", "");

    // Issue a scoped router token (`rvrt_...`) bound strictly to `(tenant=10, service="web")`.
    let rt_resp = http(
        internal_api,
        "POST",
        "/internal/v1/services/web/router-tokens",
        &admin_h,
        r#"{"label":"live-web-router"}"#,
    );
    assert_eq!(rt_resp.status, 201, "issue router token: {}", rt_resp.body);
    let web_router_token = json_str(&rt_resp.body, "token").expect("router token");
    let web_router_token_id = json_str(&rt_resp.body, "token_id").expect("router token_id");
    assert!(web_router_token.starts_with("rvrt_"), "{web_router_token}");

    let web_router_client = ApiClientConfig::new(internal_api).with_bearer_token(&web_router_token);
    let feed = ServiceAuthFeed::start(ServiceAuthFeedConfig {
        poll_interval: POLL,
        ..ServiceAuthFeedConfig::new(web_router_client.clone(), "web", 10)
    })
    .expect("start feed");
    let hosts: Arc<dyn IngressDirectory> = Arc::new(ApiIngressDirectory::new(
        ApiIngressDirectoryConfig::new(web_router_client.clone())
            .with_ttls(Duration::from_millis(200), Duration::from_millis(200)),
    ));
    let pool = Arc::new(ServicePool::new(
        "web".into(),
        10,
        BalancingPolicy::LeastInFlight,
        false,
    ));
    pool.add_replica(JobId::new(0, 7), replica.addr);
    let router = ServiceRouter::start(
        ServiceRouterConfig {
            service_id: "web".into(),
            tenant_id: 10,
            auth: feed.auth_config(),
            ..ServiceRouterConfig::default()
        }
        .with_service_hosts(hosts),
        pool,
    )
    .expect("start router");
    let at = router.local_addr();
    let get = |host: &str, path: &str, token: Option<&str>| {
        let bearer = token.map(|t| format!("Bearer {t}"));
        let mut h = vec![("Host", host)];
        if let Some(ref b) = bearer {
            h.push(("Authorization", b.as_str()));
        }
        http(at, "GET", path, &h, "")
    };

    // No token exists yet and the service requires one.
    assert_eq!(get(WEB_HOST, "/", None).status, 401);

    // Issue a token through the API; the router admits it within the poll cadence.
    let issued = http(
        api,
        "POST",
        "/v1/services/web/tokens",
        &tenant_h,
        r#"{"label":"edge-live"}"#,
    );
    assert_eq!(issued.status, 201, "issue: {}", issued.body);
    let token = json_str(&issued.body, "token").unwrap();
    let token_id = json_str(&issued.body, "token_id").unwrap();
    assert!(token.starts_with("rvst_"));
    let lag = until(MAX_AGE, "issued token admitted", || {
        get(WEB_HOST, "/", Some(&token)).status == 200
    });
    println!("issued token admitted after {lag:?}");
    let reached = replica.hits.load(Ordering::Acquire);
    assert!(reached >= 1);

    let last = if token.ends_with('0') { '1' } else { '0' };
    let wrong_secret = format!("{}{last}", &token[..token.len() - 1]);
    assert_eq!(get(WEB_HOST, "/", Some(&wrong_secret)).status, 401);
    assert_eq!(get(WEB_HOST, "/", None).status, 401);
    assert_eq!(get(WEB_HOST, &format!("/?token={token}"), None).status, 401);
    assert_eq!(
        get("other.apps.rvisor.local", "/", Some(&token)).status,
        404
    );
    assert_eq!(replica.hits.load(Ordering::Acquire), reached);

    // A verified custom domain of the same service is served; once its route is deleted the
    // API answers `403 domain_revoked` and the router refuses it.
    let d = http(
        api,
        "POST",
        "/v1/ingress/domains",
        &tenant_h,
        &format!(r#"{{"hostname":"{SHOP_HOST}"}}"#),
    );
    assert_eq!(d.status, 201, "register domain: {}", d.body);
    let txt = json_str(&d.body, "txt_token").unwrap();
    route(SHOP_HOST, "web", "token");
    until(Duration::from_secs(2), "unverified domain refused", || {
        get(SHOP_HOST, "/", Some(&token)).status == 404
    });
    let v = http(
        internal_api,
        "POST",
        &format!("/internal/v1/ingress/domains/{SHOP_HOST}/verify"),
        &admin_h,
        &format!(r#"{{"txt_token":"{txt}"}}"#),
    );
    assert_eq!(v.status, 200, "verify domain: {}", v.body);
    until(Duration::from_secs(2), "verified domain served", || {
        get(SHOP_HOST, "/", Some(&token)).status == 200
    });
    let del = http(
        api,
        "DELETE",
        &format!("/v1/ingress/routes?host={SHOP_HOST}"),
        &tenant_h,
        "",
    );
    assert_eq!(del.status, 200, "delete custom route: {}", del.body);
    until(Duration::from_secs(2), "revoked domain refused", || {
        let r = get(SHOP_HOST, "/", Some(&token));
        r.status == 404
    });
    assert_eq!(get(WEB_HOST, "/", Some(&token)).status, 200);

    // Revoke the token: denied within `max_age_ms` of the revoke.
    let revoked_at = Instant::now();
    let r = http(
        api,
        "DELETE",
        &format!("/v1/services/web/tokens/{token_id}"),
        &tenant_h,
        "",
    );
    assert_eq!(r.status, 200, "revoke: {}", r.body);
    until(MAX_AGE, "revoked token refused", || {
        get(WEB_HOST, "/", Some(&token)).status == 401
    });
    println!(
        "revoked token refused {:?} after the revoke",
        revoked_at.elapsed()
    );

    // `auth_required` comes from the API: a service declared public admits a tokenless request.
    route("open.apps.rvisor.local", "open", "public");
    let open_rt_resp = http(
        internal_api,
        "POST",
        "/internal/v1/services/open/router-tokens",
        &admin_h,
        r#"{"label":"live-open-router"}"#,
    );
    assert_eq!(
        open_rt_resp.status, 201,
        "issue open router token: {}",
        open_rt_resp.body
    );
    let open_router_token = json_str(&open_rt_resp.body, "token").expect("open router token");
    assert!(
        open_router_token.starts_with("rvrt_"),
        "{open_router_token}"
    );
    let open_feed = ServiceAuthFeed::start(ServiceAuthFeedConfig {
        poll_interval: POLL,
        ..ServiceAuthFeedConfig::new(
            ApiClientConfig::new(internal_api).with_bearer_token(&open_router_token),
            "open",
            10,
        )
    })
    .expect("start open feed");
    until(MAX_AGE, "public service admitted", || {
        open_feed.auth().allows(None, Instant::now())
    });

    // Scoped router token isolation: `web`'s router token MUST receive 403 when querying
    // `open`'s service-auth or looking up `open.apps.rvisor.local`.
    let web_rt_auth = format!("Bearer {web_router_token}");
    let web_rt_h = [("Authorization", web_rt_auth.as_str())];
    assert_eq!(
        http(
            internal_api,
            "GET",
            "/internal/v1/ingress/service-auth?service_id=open",
            &web_rt_h,
            ""
        )
        .status,
        403,
        "scoped router token must not read another service's auth"
    );
    assert_eq!(
        http(
            internal_api,
            "GET",
            "/internal/v1/ingress/lookup?host=open.apps.rvisor.local",
            &web_rt_h,
            ""
        )
        .status,
        403,
        "scoped router token must not look up another service's host"
    );

    // Deleting the service's only route makes the API answer `404` / revoke its router token:
    // the feed that was admitting now denies everything.
    let del = http(
        api,
        "DELETE",
        "/v1/ingress/routes?host=open.apps.rvisor.local",
        &tenant_h,
        "",
    );
    assert_eq!(del.status, 200, "delete open route: {}", del.body);
    // Well inside `max_age`: clearing on 401/404 denies this fast.
    until(MAX_AGE / 3, "deleted service denied", || {
        !open_feed.auth().allows(None, Instant::now())
    });

    // Service tokens are stripped before the replica: it never saw an `Authorization` header.
    assert!(replica.hits.load(Ordering::Acquire) >= 3);
    assert_eq!(replica.saw_authorization.load(Ordering::Acquire), 0);

    // `ecdsa_p384_sha384` through the edge sign client using the SCOPED router token:
    // the API signs with a stored P-384 platform wildcard key (tenant 0).
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P384_SHA384_ASN1_SIGNING, &rng).unwrap();
    let public = EcdsaKeyPair::from_pkcs8(&ECDSA_P384_SHA384_ASN1_SIGNING, pkcs8.as_ref(), &rng)
        .unwrap()
        .public_key()
        .as_ref()
        .to_vec();
    let c = http(
        internal_api,
        "POST",
        "/internal/v1/ingress/wildcard-certs",
        &admin_h,
        &format!(
            r#"{{"cert_chain_pem":"-----BEGIN CERTIFICATE-----\nP384\n-----END CERTIFICATE-----\n","private_key":"{}"}}"#,
            base64_encode(pkcs8.as_ref())
        ),
    );
    assert_eq!(c.status, 201, "store P-384 cert: {}", c.body);
    let wildcard_cert_id_str = json_str(&c.body, "cert_id").expect("wildcard cert_id");
    let wildcard_cert_id = rvisor_common::id::parse_opaque_id_u64(
        rvisor_common::id::ID_PREFIX_CERT,
        &wildcard_cert_id_str,
    )
    .expect("parse wildcard cert_id");
    let payload = build_tls13_server_cert_verify_payload(&[0x38; 48]).unwrap();
    let signer = HttpRemoteSignBackend::new(web_router_client);
    let sig = signer
        .sign(&SignRequest {
            hostname: WEB_HOST.into(),
            tenant_id: 0,
            cert_id: wildcard_cert_id,
            scheme: RemoteSignScheme::EcdsaP384Sha384,
            payload: payload.clone(),
        })
        .expect("P-384 remote sign with scoped router token");
    UnparsedPublicKey::new(&ECDSA_P384_SHA384_ASN1, &public)
        .verify(&payload, &sig)
        .expect("P-384 signature from the API must verify");

    // Scoped router token MUST receive 403 when attempting to sign for another host / tenant.
    let foreign_sign_body = format!(
        r#"{{"hostname":"other.apps.rvisor.local","tenant_id":10,"cert_id":{wildcard_cert_id},"scheme":"ecdsa_p384_sha384","payload_b64":"{}"}}"#,
        base64_encode(&payload)
    );
    assert_eq!(
        http(
            internal_api,
            "POST",
            "/internal/v1/ingress/sign",
            &web_rt_h,
            &foreign_sign_body
        )
        .status,
        403,
        "scoped router token must not sign for a foreign host"
    );

    // Revoke the scoped router token: all three routes must immediately return 401.
    let revoke_rt = http(
        internal_api,
        "DELETE",
        &format!("/internal/v1/services/web/router-tokens/{web_router_token_id}"),
        &admin_h,
        "",
    );
    assert_eq!(
        revoke_rt.status, 200,
        "revoke router token: {}",
        revoke_rt.body
    );
    assert_eq!(
        http(
            internal_api,
            "GET",
            "/internal/v1/ingress/service-auth?service_id=web",
            &web_rt_h,
            ""
        )
        .status,
        401,
        "revoked router token must get 401 on service-auth"
    );
    assert_eq!(
        http(
            internal_api,
            "GET",
            &format!("/internal/v1/ingress/lookup?host={WEB_HOST}"),
            &web_rt_h,
            ""
        )
        .status,
        401,
        "revoked router token must get 401 on ingress lookup"
    );
    let own_sign_body = format!(
        r#"{{"hostname":"{WEB_HOST}","tenant_id":10,"cert_id":{wildcard_cert_id},"scheme":"ecdsa_p384_sha384","payload_b64":"{}"}}"#,
        base64_encode(&payload)
    );
    assert_eq!(
        http(
            internal_api,
            "POST",
            "/internal/v1/ingress/sign",
            &web_rt_h,
            &own_sign_body
        )
        .status,
        401,
        "revoked router token must get 401 on remote sign"
    );

    drop(router);
    drop((feed, open_feed));
}
