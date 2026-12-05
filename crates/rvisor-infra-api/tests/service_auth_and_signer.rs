#![forbid(unsafe_code)]

//! Issue #210 service bearer tokens and issue #105 in-process `ring` signer, over HTTP.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ring::rand::SystemRandom;
use ring::signature::{
    ECDSA_P256_SHA256_ASN1, ECDSA_P256_SHA256_ASN1_SIGNING, ECDSA_P384_SHA384_ASN1,
    ECDSA_P384_SHA384_ASN1_SIGNING, ED25519, EcdsaKeyPair, Ed25519KeyPair, KeyPair,
    UnparsedPublicKey, VerificationAlgorithm,
};
use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, BalancingPolicy, DEFAULT_SERVICE_AUTH_REQUIRED,
    DomainOwnership, ExposureMode, IngressDirectory, IngressTarget, IngressTlsMode,
    PrivateKeyBytes, RingIngressRemoteSigner, ServiceAuthMode, TenantQuotaMode, TenantRecord,
    TenantRegistry, build_tls13_server_cert_verify_payload, service_token_hash,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{JobId, LeaderTerm, TenantId};

const ADMIN: &str = "Bearer svc-admin";
const SIGNER: &str = "Bearer svc-signer";

fn temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("{prefix}-"))
        .tempdir()
        .expect("create temp dir")
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Resp {
    status: u16,
    body: String,
}

fn http(addr: SocketAddr, method: &str, path: &str, auth: Option<&str>, body: &str) -> Resp {
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n");
    if let Some(a) = auth {
        req.push_str(&format!("Authorization: {a}\r\n"));
    }
    req.push_str(&format!(
        "Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    stream.write_all(req.as_bytes()).unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let status = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).unwrap();
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            len = v.trim().parse().unwrap();
        }
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).unwrap();
    Resp {
        status,
        body: String::from_utf8(body).unwrap(),
    }
}

fn json_str(body: &str, key: &str) -> Option<String> {
    let pat = format!(r#""{key}":""#);
    let start = body.find(&pat)? + pat.len();
    let end = body[start..].find('"')?;
    Some(body[start..start + end].to_owned())
}

fn json_bool(body: &str, key: &str) -> Option<bool> {
    let pat = format!(r#""{key}":"#);
    let rest = &body[body.find(&pat)? + pat.len()..];
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64(input: &[u8]) -> String {
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(B64[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn unb64(input: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0;
    for c in input.bytes().filter(|&c| c != b'=') {
        acc = (acc << 6) | B64.iter().position(|&b| b == c).unwrap() as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

fn pem(der: &[u8]) -> String {
    let body = b64(der);
    let lines: Vec<&str> = body
        .as_bytes()
        .chunks(64)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect();
    format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        lines.join("\n")
    )
}

fn embedded_api(tenants: TenantRegistry) -> ApiServer {
    ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
        )
        .with_api_key(Some("svc-admin".into()))
        .with_ingress_signer_token(Some("svc-signer".into()))
        .with_tenants(tenants)
        .with_ingress(IngressDirectory::new("apps.rvisor.local").unwrap())
        .with_ingress_remote_signer(Arc::new(RingIngressRemoteSigner::new())),
    )
    .expect("start api")
}

fn verified_domain(api: &ApiServer, tid: TenantId, host: &str) {
    let rec = api.ingress().register_custom_domain(tid, host).unwrap();
    let DomainOwnership::PendingOwnership { txt_token } = rec.ownership else {
        panic!("expected pending ownership");
    };
    api.ingress()
        .verify_custom_domain(tid, true, host, &txt_token)
        .unwrap();
}

fn pool(service_id: &str, tid: TenantId, auth_mode: ServiceAuthMode) -> IngressTarget {
    IngressTarget::ReplicaPool {
        service_id: service_id.into(),
        tenant_id: tid,
        balancing_policy: BalancingPolicy::RoundRobin,
        scale_from_zero: true,
        drain_timeout_ms: 1_000,
        hold_timeout_ms: None,
        max_held: None,
        replicas: vec![],
        auth_mode,
    }
}

fn verify(int_addr: SocketAddr, service_id: &str, token: Option<&str>) -> Resp {
    let body = match token {
        Some(t) => format!(r#"{{"service_id":"{service_id}","token":"{t}"}}"#),
        None => format!(r#"{{"service_id":"{service_id}"}}"#),
    };
    http(
        int_addr,
        "POST",
        "/internal/v1/ingress/service-auth/verify",
        Some(SIGNER),
        &body,
    )
}

fn allowed(int_addr: SocketAddr, service_id: &str, token: Option<&str>) -> bool {
    let r = verify(int_addr, service_id, token);
    assert_eq!(r.status, 200, "body={}", r.body);
    json_bool(&r.body, "allowed").expect("allowed field")
}

fn two_tenants() -> (TenantRegistry, String, String) {
    let tenants = TenantRegistry::new();
    for (tid, name) in [(10, "a"), (20, "b")] {
        tenants
            .create_tenant(TenantRecord::new(tid, name, TenantQuotaMode::HomeShard))
            .unwrap();
    }
    let ka = format!(
        "Bearer {}",
        tenants.issue_api_key(10, "a").unwrap().plaintext_key
    );
    let kb = format!(
        "Bearer {}",
        tenants.issue_api_key(20, "b").unwrap().plaintext_key
    );
    (tenants, ka, kb)
}

#[test]
fn ring_signer_signs_every_scheme_and_signatures_verify() {
    let api = embedded_api(TenantRegistry::new());
    let int_addr = api.internal_addr();
    let rng = SystemRandom::new();

    let p256 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let p384 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P384_SHA384_ASN1_SIGNING, &rng).unwrap();
    let ed = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let p256_pub = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, p256.as_ref(), &rng)
        .unwrap()
        .public_key()
        .as_ref()
        .to_vec();
    let p384_pub = EcdsaKeyPair::from_pkcs8(&ECDSA_P384_SHA384_ASN1_SIGNING, p384.as_ref(), &rng)
        .unwrap()
        .public_key()
        .as_ref()
        .to_vec();
    let ed_pub = Ed25519KeyPair::from_pkcs8(ed.as_ref())
        .unwrap()
        .public_key()
        .as_ref()
        .to_vec();

    // PEM, base64 DER text (the edge's convention), and raw DER are all accepted.
    type Case<'a> = (
        &'a str,
        u64,
        Vec<u8>,
        &'a str,
        &'static dyn VerificationAlgorithm,
        &'a [u8],
    );
    let cases: [Case<'_>; 3] = [
        (
            "p256.example.com",
            31,
            pem(p256.as_ref()).into_bytes(),
            "ecdsa_p256_sha256",
            &ECDSA_P256_SHA256_ASN1,
            &p256_pub,
        ),
        (
            "p384.example.com",
            32,
            b64(p384.as_ref()).into_bytes(),
            "ecdsa_p384_sha384",
            &ECDSA_P384_SHA384_ASN1,
            &p384_pub,
        ),
        (
            "ed.example.com",
            33,
            ed.as_ref().to_vec(),
            "ed25519",
            &ED25519,
            &ed_pub,
        ),
    ];
    for (host, cid, key, scheme, alg, public) in cases {
        verified_domain(&api, 10, host);
        api.certs()
            .store_verified_custom_cert(
                api.ingress(),
                10,
                cid,
                host,
                "-----BEGIN CERTIFICATE-----\nX\n-----END CERTIFICATE-----\n".into(),
                PrivateKeyBytes::new(key),
                None,
            )
            .unwrap();
        api.ingress()
            .upsert_route(
                10,
                true,
                host,
                ExposureMode::DedicatedUrl,
                IngressTarget::SingleJob {
                    job_id: JobId::new(0, cid),
                    network_id: 10,
                    port: 8443,
                    tls_mode: IngressTlsMode::Terminate,
                    auth_mode: Default::default(),
                },
                Some(cid),
            )
            .unwrap();

        for hash_len in [32usize, 48] {
            let payload = build_tls13_server_cert_verify_payload(&vec![0x5a; hash_len]).unwrap();
            let r = http(
                int_addr,
                "POST",
                "/internal/v1/ingress/sign",
                Some(SIGNER),
                &format!(
                    r#"{{"hostname":"{host}","tenant_id":10,"cert_id":{cid},"scheme":"{scheme}","payload_b64":"{}"}}"#,
                    b64(&payload)
                ),
            );
            assert_eq!(r.status, 200, "{scheme}: body={}", r.body);
            let sig = unb64(&json_str(&r.body, "signature_b64").unwrap());
            UnparsedPublicKey::new(alg, public)
                .verify(&payload, &sig)
                .unwrap_or_else(|_| panic!("{scheme} signature must verify"));
            let mut tampered = payload.clone();
            *tampered.last_mut().unwrap() ^= 1;
            assert!(
                UnparsedPublicKey::new(alg, public)
                    .verify(&tampered, &sig)
                    .is_err()
            );
        }
    }

    // A key that does not match the requested scheme is refused, not signed with.
    let payload = build_tls13_server_cert_verify_payload(&[1; 32]).unwrap();
    let r = http(
        int_addr,
        "POST",
        "/internal/v1/ingress/sign",
        Some(SIGNER),
        &format!(
            r#"{{"hostname":"p256.example.com","tenant_id":10,"cert_id":31,"scheme":"ed25519","payload_b64":"{}"}}"#,
            b64(&payload)
        ),
    );
    assert_eq!(r.status, 400, "body={}", r.body);
    assert_eq!(
        json_str(&r.body, "error").as_deref(),
        Some("unsupported_scheme")
    );
}

#[test]
fn standalone_binary_signs_out_of_the_box() {
    let dir = temp_dir("rvisor-api-svc-sign");
    let addr_file = dir.path().join("addr");
    let internal_addr_file = dir.path().join("internal-addr");
    let child = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-api"))
        .args(["--listen", "127.0.0.1:0", "--state-dir"])
        .arg(dir.path())
        .arg("--addr-file")
        .arg(&addr_file)
        .arg("--internal-addr-file")
        .arg(&internal_addr_file)
        .args([
            "--api-key",
            "svc-admin",
            "--ingress-signer-token",
            "svc-signer",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rvisor-infra-api");
    let _guard = ChildGuard(child);
    let addr = wait_for_addr(&addr_file);
    let int_addr = wait_for_addr(&internal_addr_file);

    let rng = SystemRandom::new();
    let ed = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let ed_pub = Ed25519KeyPair::from_pkcs8(ed.as_ref())
        .unwrap()
        .public_key()
        .as_ref()
        .to_vec();
    let key_json = pem(ed.as_ref()).replace('\n', "\\n");
    let r = http(
        int_addr,
        "POST",
        "/internal/v1/ingress/wildcard-certs",
        Some(ADMIN),
        &format!(
            r#"{{"cert_chain_pem":"-----BEGIN CERTIFICATE-----\nW\n-----END CERTIFICATE-----\n","private_key":"{key_json}"}}"#
        ),
    );
    assert_eq!(r.status, 201, "body={}", r.body);
    let sb = http(
        addr,
        "POST",
        "/v1/sandboxes",
        Some(ADMIN),
        r#"{"tenant_id":5,"spec_digest":"1111111111111111111111111111111111111111111111111111111111111111","wait":false}"#,
    );
    assert_eq!(sb.status, 201, "body={}", sb.body);
    let sb_job_id = json_str(&sb.body, "job_id").expect("created job_id");
    let r = http(
        addr,
        "POST",
        "/v1/ingress/routes",
        Some(ADMIN),
        &format!(
            r#"{{"hostname":"bin.apps.rvisor.local","tenant_id":5,"target":{{"kind":"single_job","job_id":"{sb_job_id}","network_id":5,"port":8443}}}}"#
        ),
    );
    assert_eq!(r.status, 201, "body={}", r.body);

    let payload = build_tls13_server_cert_verify_payload(&[7; 32]).unwrap();
    let r = http(
        int_addr,
        "POST",
        "/internal/v1/ingress/sign",
        Some(SIGNER),
        &format!(
            r#"{{"hostname":"bin.apps.rvisor.local","tenant_id":0,"cert_id":1,"scheme":"ed25519","payload_b64":"{}"}}"#,
            b64(&payload)
        ),
    );
    assert_eq!(r.status, 200, "body={}", r.body);
    let sig = unb64(&json_str(&r.body, "signature_b64").unwrap());
    UnparsedPublicKey::new(&ED25519, &ed_pub)
        .verify(&payload, &sig)
        .expect("binary signature must verify");
}

fn wait_for_addr(path: &Path) -> SocketAddr {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(s) = fs::read_to_string(path)
            && let Ok(a) = s.trim().parse()
        {
            return a;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("no addr file at {}", path.display());
}

#[test]
fn service_tokens_issue_revoke_verify_and_isolate_tenants() {
    let (tenants, ka, kb) = two_tenants();
    let api = embedded_api(tenants);
    let addr = api.local_addr();
    let int_addr = api.internal_addr();

    // A server declared without `auth` requires a token by default.
    let r = http(
        addr,
        "POST",
        "/v1/ingress/routes",
        Some(&ka),
        r#"{"hostname":"web.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"web","network_id":10}}"#,
    );
    assert_eq!(r.status, 201, "body={}", r.body);
    assert_eq!(
        json_str(&r.body, "auth").as_deref(),
        Some(ServiceAuthMode::default().as_public_str())
    );
    const { assert!(DEFAULT_SERVICE_AUTH_REQUIRED) };
    for (tid, host, sid, mode) in [
        (
            10,
            "api-a.apps.rvisor.local",
            "api",
            ServiceAuthMode::BearerToken,
        ),
        (
            20,
            "shop.apps.rvisor.local",
            "shop",
            ServiceAuthMode::BearerToken,
        ),
        (
            20,
            "open.apps.rvisor.local",
            "open",
            ServiceAuthMode::Public,
        ),
    ] {
        api.ingress()
            .upsert_route(
                tid,
                false,
                host,
                ExposureMode::SharedProxy,
                pool(sid, tid, mode),
                None,
            )
            .unwrap();
    }

    let issue = |auth: &str, path: &str| http(addr, "POST", path, Some(auth), r#"{"label":"ci"}"#);
    let r = issue(&ka, "/v1/services/web/tokens");
    assert_eq!(r.status, 201, "body={}", r.body);
    let web_tok = json_str(&r.body, "token").unwrap();
    let web_id = json_str(&r.body, "token_id").unwrap();
    assert!(web_tok.starts_with("rvst_"));
    assert!(web_id.starts_with("tok-"), "web_id={web_id}");
    let shop_tok = json_str(&issue(&kb, "/v1/services/shop/tokens").body, "token").unwrap();
    let r = issue(&ka, "/v1/service-tokens");
    assert_eq!(r.status, 201, "body={}", r.body);
    let ws_tok = json_str(&r.body, "token").unwrap();

    // Tenant B cannot mint on A's service and only ever sees its own (none) there.
    assert_eq!(issue(&kb, "/v1/services/web/tokens").status, 404);
    let b_list = http(addr, "GET", "/v1/services/web/tokens", Some(&kb), "");
    assert_eq!(b_list.status, 200);
    assert!(
        b_list.body.contains(r#""tokens":[]"#),
        "body={}",
        b_list.body
    );
    assert_eq!(issue(&ka, "/v1/services/missing/tokens").status, 404);
    assert_eq!(
        http(addr, "POST", "/v1/services/web/tokens", None, "").status,
        401
    );

    // Listing never returns the secret.
    let list = http(addr, "GET", "/v1/services/web/tokens", Some(&ka), "");
    assert_eq!(list.status, 200);
    assert!(list.body.contains(&web_id));
    assert!(!list.body.contains(&web_tok));

    assert!(allowed(int_addr, "web", Some(&web_tok)));
    assert!(!allowed(int_addr, "api", Some(&web_tok)), "service-scoped");
    assert!(allowed(int_addr, "api", Some(&ws_tok)), "workspace-scoped");
    assert!(!allowed(int_addr, "web", None));
    assert!(!allowed(int_addr, "web", Some("rvst_nope.nope")));
    // Cross-tenant: neither a service nor a workspace token crosses the tenant line.
    assert!(!allowed(int_addr, "web", Some(&shop_tok)));
    assert!(!allowed(int_addr, "shop", Some(&web_tok)));
    assert!(!allowed(int_addr, "shop", Some(&ws_tok)));
    assert!(allowed(int_addr, "shop", Some(&shop_tok)));
    // A public server skips the check.
    assert!(allowed(int_addr, "open", None));
    assert_eq!(verify(int_addr, "ghost", Some(&web_tok)).status, 404);

    // Tokens are never taken from a URL.
    let r = http(
        int_addr,
        "POST",
        &format!("/internal/v1/ingress/service-auth/verify?token={web_tok}"),
        Some(SIGNER),
        r#"{"service_id":"web"}"#,
    );
    assert_eq!(r.status, 400, "body={}", r.body);
    assert_eq!(
        json_str(&r.body, "error").as_deref(),
        Some("query_not_allowed")
    );

    // Internal endpoints: tenant keys 403, nothing 401.
    assert_eq!(
        http(
            int_addr,
            "POST",
            "/internal/v1/ingress/service-auth/verify",
            Some(&ka),
            r#"{"service_id":"web"}"#
        )
        .status,
        403
    );
    assert_eq!(
        http(
            int_addr,
            "GET",
            "/internal/v1/ingress/service-auth?service_id=web",
            None,
            ""
        )
        .status,
        401
    );

    // The snapshot carries salted hashes only, and checks out locally.
    let snap = http(
        int_addr,
        "GET",
        "/internal/v1/ingress/service-auth?service_id=web",
        Some(SIGNER),
        "",
    );
    assert_eq!(snap.status, 200, "body={}", snap.body);
    assert!(!snap.body.contains(&web_tok) && !snap.body.contains(&ws_tok));
    assert_eq!(json_bool(&snap.body, "auth_required"), Some(true));
    assert!(
        snap.body.contains(r#""max_age_ms":5000"#),
        "body={}",
        snap.body
    );
    let token_version = |b: &str| {
        let at = b.find(r#""token_version":"#).unwrap() + 16;
        b[at..]
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap()
            .to_owned()
    };
    let before = token_version(&snap.body);
    assert_eq!(issue(&kb, "/v1/service-tokens").status, 201);
    let again = http(
        int_addr,
        "GET",
        "/internal/v1/ingress/service-auth?service_id=web",
        Some(SIGNER),
        "",
    );
    assert_eq!(
        token_version(&again.body),
        before,
        "B's churn must not move A's version"
    );
    let id_at = snap
        .body
        .find(&format!(r#""token_id":"{web_id}""#))
        .unwrap();
    let entry = &snap.body[snap.body[..id_at].rfind('{').unwrap()..id_at];
    let salt: [u8; 16] = hex(&json_str(entry, "salt_hex").unwrap())
        .try_into()
        .unwrap();
    let hash = hex(&json_str(entry, "hash_hex").unwrap());
    assert_eq!(service_token_hash(&salt, &web_tok).to_vec(), hash);

    // Revoke: denied after, a repeat is 404, and B cannot revoke A's token.
    let del = format!("/v1/services/web/tokens/{web_id}");
    assert_eq!(http(addr, "DELETE", &del, Some(&kb), "").status, 404);
    assert!(allowed(int_addr, "web", Some(&web_tok)));
    assert_eq!(http(addr, "DELETE", &del, Some(&ka), "").status, 200);
    assert!(!allowed(int_addr, "web", Some(&web_tok)));
    assert_eq!(http(addr, "DELETE", &del, Some(&ka), "").status, 404);
    assert!(!allowed(int_addr, "web", Some(&web_tok)));
    let snap2 = http(
        int_addr,
        "GET",
        "/internal/v1/ingress/service-auth?service_id=web",
        Some(ADMIN),
        "",
    );
    assert!(!snap2.body.contains(&web_id));
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn deleted_service_drops_its_tokens_and_tombstones_its_custom_domain() {
    let (tenants, ka, kb) = two_tenants();
    let api = embedded_api(tenants);
    let addr = api.local_addr();
    let int_addr = api.internal_addr();
    verified_domain(&api, 10, "shop.a-corp.example");
    for host in ["shop.a-corp.example", "web.apps.rvisor.local"] {
        api.ingress()
            .upsert_route(
                10,
                false,
                host,
                ExposureMode::DedicatedUrl,
                pool("web", 10, ServiceAuthMode::BearerToken),
                None,
            )
            .unwrap();
    }
    let tok = json_str(
        &http(addr, "POST", "/v1/services/web/tokens", Some(&ka), "").body,
        "token",
    )
    .unwrap();
    assert!(allowed(int_addr, "web", Some(&tok)));

    // Detaching the custom domain alone keeps the service and its tokens.
    let r = http(
        addr,
        "DELETE",
        "/v1/ingress/routes?host=shop.a-corp.example",
        Some(&ka),
        "",
    );
    assert_eq!(r.status, 200, "body={}", r.body);
    assert!(allowed(int_addr, "web", Some(&tok)));

    // The domain is a tombstone: lookups fail closed with 403 and a retried upsert cannot rebind.
    let look = http(
        int_addr,
        "GET",
        "/internal/v1/ingress/lookup?host=shop.a-corp.example",
        Some(ADMIN),
        "",
    );
    assert_eq!(look.status, 403, "body={}", look.body);
    assert_eq!(
        json_str(&look.body, "error").as_deref(),
        Some("domain_revoked")
    );
    let retry = http(
        addr,
        "POST",
        "/v1/ingress/routes",
        Some(&ka),
        r#"{"hostname":"shop.a-corp.example","target":{"kind":"replica_pool","service_id":"web","network_id":10}}"#,
    );
    assert_eq!(retry.status, 403, "body={}", retry.body);
    // Another tenant can only start over with a fresh proof of ownership.
    let claim = http(
        addr,
        "POST",
        "/v1/ingress/domains",
        Some(&kb),
        r#"{"hostname":"shop.a-corp.example"}"#,
    );
    assert_eq!(claim.status, 201, "body={}", claim.body);
    assert_eq!(
        json_str(&claim.body, "ownership_state").as_deref(),
        Some("pending_ownership")
    );
    assert_eq!(
        http(
            int_addr,
            "GET",
            "/internal/v1/ingress/lookup?host=shop.a-corp.example",
            Some(ADMIN),
            ""
        )
        .status,
        403
    );

    // Deleting the last route deletes the service: its tokens go with it, and a new service of
    // the same name (by anyone) does not inherit them.
    let r = http(
        addr,
        "DELETE",
        "/v1/ingress/routes?host=web.apps.rvisor.local",
        Some(&ka),
        "",
    );
    assert_eq!(r.status, 200, "body={}", r.body);
    assert_eq!(verify(int_addr, "web", Some(&tok)).status, 404);
    api.ingress()
        .upsert_route(
            20,
            false,
            "web-b.apps.rvisor.local",
            ExposureMode::SharedProxy,
            pool("web", 20, ServiceAuthMode::BearerToken),
            None,
        )
        .unwrap();
    assert!(!allowed(int_addr, "web", Some(&tok)));
    api.ingress()
        .delete_route(20, false, "web-b.apps.rvisor.local")
        .unwrap();
    api.ingress()
        .upsert_route(
            10,
            false,
            "web.apps.rvisor.local",
            ExposureMode::SharedProxy,
            pool("web", 10, ServiceAuthMode::BearerToken),
            None,
        )
        .unwrap();
    assert!(!allowed(int_addr, "web", Some(&tok)));
}

#[test]
fn mixed_route_auth_modes_fail_closed() {
    let api = embedded_api(TenantRegistry::new());
    let int_addr = api.internal_addr();
    for (host, mode) in [
        ("m1.apps.rvisor.local", ServiceAuthMode::Public),
        ("m2.apps.rvisor.local", ServiceAuthMode::BearerToken),
    ] {
        api.ingress()
            .upsert_route(
                10,
                true,
                host,
                ExposureMode::SharedProxy,
                pool("mixed", 10, mode),
                None,
            )
            .unwrap();
    }
    assert!(!allowed(int_addr, "mixed", None));
    // Lookup reports the service's effective mode even on the host whose route says public.
    let look = http(
        int_addr,
        "GET",
        "/internal/v1/ingress/lookup?host=m1.apps.rvisor.local",
        Some(ADMIN),
        "",
    );
    assert_eq!(look.status, 200, "body={}", look.body);
    assert_eq!(
        json_str(&look.body, "auth_mode").as_deref(),
        Some("bearer_token")
    );
    api.ingress()
        .upsert_route(
            10,
            true,
            "m2.apps.rvisor.local",
            ExposureMode::SharedProxy,
            pool("mixed", 10, ServiceAuthMode::Public),
            None,
        )
        .unwrap();
    assert!(allowed(int_addr, "mixed", None));
    let look = http(
        int_addr,
        "GET",
        "/internal/v1/ingress/lookup?host=m1.apps.rvisor.local",
        Some(ADMIN),
        "",
    );
    assert_eq!(json_str(&look.body, "auth_mode").as_deref(), Some("public"));

    // A single job's mode is recorded but not enforced yet, so lookup does not advertise it.
    api.ingress()
        .upsert_route(
            10,
            true,
            "one.apps.rvisor.local",
            ExposureMode::SharedProxy,
            IngressTarget::SingleJob {
                job_id: JobId::new(0, 9),
                network_id: 10,
                port: 8443,
                tls_mode: IngressTlsMode::Terminate,
                auth_mode: ServiceAuthMode::default(),
            },
            None,
        )
        .unwrap();
    let look = http(
        int_addr,
        "GET",
        "/internal/v1/ingress/lookup?host=one.apps.rvisor.local",
        Some(ADMIN),
        "",
    );
    assert_eq!(look.status, 200, "body={}", look.body);
    assert!(!look.body.contains("auth_mode"), "body={}", look.body);
}

#[test]
fn freed_platform_label_is_held_for_its_last_owner() {
    let (tenants, ka, kb) = two_tenants();
    let api = embedded_api(tenants);
    let addr = api.local_addr();
    let int_addr = api.internal_addr();
    for (host, sid) in [
        ("shop.apps.rvisor.local", "shop"),
        ("api-a.apps.rvisor.local", "api"),
    ] {
        api.ingress()
            .upsert_route(
                10,
                false,
                host,
                ExposureMode::SharedProxy,
                pool(sid, 10, ServiceAuthMode::BearerToken),
                None,
            )
            .unwrap();
    }
    let ws = json_str(
        &http(addr, "POST", "/v1/service-tokens", Some(&ka), "").body,
        "token",
    )
    .unwrap();
    assert!(allowed(int_addr, "shop", Some(&ws)));
    let r = http(
        addr,
        "DELETE",
        "/v1/ingress/routes?host=shop.apps.rvisor.local",
        Some(&ka),
        "",
    );
    assert_eq!(r.status, 200, "body={}", r.body);

    // B cannot take the label A's clients still send A's workspace token to.
    let steal = r#"{"hostname":"shop.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"b-shop","network_id":20}}"#;
    let r = http(addr, "POST", "/v1/ingress/routes", Some(&kb), steal);
    assert_eq!(r.status, 409, "body={}", r.body);
    assert!(allowed(int_addr, "api", Some(&ws)));

    // A can take it back at any time; the hold ends with that.
    let back = r#"{"hostname":"shop.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"shop","network_id":10}}"#;
    assert_eq!(
        http(addr, "POST", "/v1/ingress/routes", Some(&ka), back).status,
        201
    );

    // Deleting it again starts a fresh hold (expiry is a unit test with an injected clock).
    let r = http(
        addr,
        "DELETE",
        "/v1/ingress/routes?host=shop.apps.rvisor.local",
        Some(&ka),
        "",
    );
    assert_eq!(r.status, 200, "body={}", r.body);
    assert_eq!(
        http(addr, "POST", "/v1/ingress/routes", Some(&kb), steal).status,
        409
    );
}

#[test]
fn retargeted_service_drops_tokens_and_owner_can_still_manage_them() {
    let (tenants, ka, _kb) = two_tenants();
    let api = embedded_api(tenants);
    let addr = api.local_addr();
    let int_addr = api.internal_addr();
    let route = |sid: &str| {
        format!(
            r#"{{"hostname":"web.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"{sid}","network_id":10}}}}"#
        )
    };
    assert_eq!(
        http(addr, "POST", "/v1/ingress/routes", Some(&ka), &route("web")).status,
        201
    );
    let tok = json_str(
        &http(addr, "POST", "/v1/services/web/tokens", Some(&ka), "").body,
        "token",
    )
    .unwrap();
    // A padded id gives the same answer from verify as from the snapshot.
    assert!(allowed(int_addr, " web ", Some(&tok)));

    // Repointing the only route at another service drops `web`'s tokens.
    assert_eq!(
        http(
            addr,
            "POST",
            "/v1/ingress/routes",
            Some(&ka),
            &route("web2")
        )
        .status,
        201
    );
    assert_eq!(api.service_tokens().hashes_for(10, "web").len(), 0);
    assert_eq!(
        http(addr, "POST", "/v1/ingress/routes", Some(&ka), &route("web")).status,
        201
    );
    assert!(!allowed(int_addr, "web", Some(&tok)));

    // Tokens of a service that no longer exists can still be listed and revoked by their owner.
    let orphan = api
        .service_tokens()
        .issue(
            10,
            rvisor_infra_api::ServiceTokenScope::Service("gone".into()),
            "",
        )
        .unwrap();
    let list = http(addr, "GET", "/v1/services/gone/tokens", Some(&ka), "");
    assert_eq!(list.status, 200);
    assert!(list.body.contains(&orphan.metadata.token_id));
    let del = format!("/v1/services/gone/tokens/{}", orphan.metadata.token_id);
    assert_eq!(http(addr, "DELETE", &del, Some(&ka), "").status, 200);
    assert_eq!(
        http(addr, "POST", "/v1/services/gone/tokens", Some(&ka), "").status,
        404
    );
}

#[test]
fn retarget_one_sibling_preserves_tokens_and_auth_mode_change_syncs_all_hosts() {
    let (tenants, ka, _kb) = two_tenants();
    let api = embedded_api(tenants);
    let addr = api.local_addr();
    let int_addr = api.internal_addr();

    // Two hostnames for service `s1` under tenant 10, starting with token auth.
    for host in ["s1a.apps.rvisor.local", "s1b.apps.rvisor.local"] {
        let r = http(
            addr,
            "POST",
            "/v1/ingress/routes",
            Some(&ka),
            &format!(
                r#"{{"hostname":"{host}","target":{{"kind":"replica_pool","service_id":"s1","network_id":10,"auth":"token"}}}}"#
            ),
        );
        assert_eq!(r.status, 201, "host={host} body={}", r.body);
    }

    let svc_tok = json_str(
        &http(addr, "POST", "/v1/services/s1/tokens", Some(&ka), "").body,
        "token",
    )
    .unwrap();
    let router_tok_resp = http(
        int_addr,
        "POST",
        "/internal/v1/services/s1/router-tokens",
        Some(ADMIN),
        r#"{"label":"s1-router"}"#,
    );
    assert_eq!(router_tok_resp.status, 201, "body={}", router_tok_resp.body);
    let router_tok = format!(
        "Bearer {}",
        json_str(&router_tok_resp.body, "token").unwrap()
    );

    assert!(allowed(int_addr, "s1", Some(&svc_tok)));
    assert!(!allowed(int_addr, "s1", None));

    // Changing auth to public through hostname B updates hostname A and service-auth
    // in one version bump without revoking the router token.
    let flip = http(
        addr,
        "PUT",
        "/v1/ingress/routes",
        Some(&ka),
        r#"{"hostname":"s1b.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"s1","auth":"public"}}"#,
    );
    assert_eq!(flip.status, 201, "body={}", flip.body);
    assert!(allowed(int_addr, "s1", None));
    for host in ["s1a.apps.rvisor.local", "s1b.apps.rvisor.local"] {
        let look = http(
            int_addr,
            "GET",
            &format!("/internal/v1/ingress/lookup?host={host}"),
            Some(&router_tok),
            "",
        );
        assert_eq!(look.status, 200, "host={host} body={}", look.body);
        assert_eq!(json_str(&look.body, "auth_mode").as_deref(), Some("public"));
    }

    // Flipping back to token through hostname B restores token requirement on both hosts.
    let flip_back = http(
        addr,
        "PUT",
        "/v1/ingress/routes",
        Some(&ka),
        r#"{"hostname":"s1b.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"s1","auth":"token"}}"#,
    );
    assert_eq!(flip_back.status, 201, "body={}", flip_back.body);
    assert!(!allowed(int_addr, "s1", None));
    assert!(allowed(int_addr, "s1", Some(&svc_tok)));

    // Moving hostname A from s1 to s2 while hostname B still routes to s1 MUST NOT revoke
    // s1's service tokens or router tokens.
    let move_a = http(
        addr,
        "PUT",
        "/v1/ingress/routes",
        Some(&ka),
        r#"{"hostname":"s1a.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"s2","network_id":10}}"#,
    );
    assert_eq!(move_a.status, 201, "body={}", move_a.body);
    assert!(allowed(int_addr, "s1", Some(&svc_tok)));
    assert_eq!(
        http(
            int_addr,
            "GET",
            "/internal/v1/ingress/lookup?host=s1b.apps.rvisor.local",
            Some(&router_tok),
            ""
        )
        .status,
        200
    );
    assert_eq!(
        http(
            int_addr,
            "GET",
            "/internal/v1/ingress/lookup?host=s1a.apps.rvisor.local",
            Some(&router_tok),
            ""
        )
        .status,
        403
    );

    // Moving hostname B (the last route of s1) to s2 revokes both s1's service and router tokens.
    let move_b = http(
        addr,
        "PUT",
        "/v1/ingress/routes",
        Some(&ka),
        r#"{"hostname":"s1b.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"s2","network_id":10}}"#,
    );
    assert_eq!(move_b.status, 201, "body={}", move_b.body);
    assert_eq!(verify(int_addr, "s1", Some(&svc_tok)).status, 404);
    assert_eq!(api.service_tokens().hashes_for(10, "s1").len(), 0);
    assert_eq!(
        http(
            int_addr,
            "GET",
            "/internal/v1/ingress/service-auth?service_id=s1",
            Some(&router_tok),
            ""
        )
        .status,
        401
    );
}
