#![forbid(unsafe_code)]

//! Integration tests for Issue #433: router credentials scoped to one `(tenant_id, service_id)`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};
use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, BalancingPolicy, CertificateKeySource, DomainOwnership,
    ExposureMode, IngressDirectory, IngressTarget, PLATFORM_WILDCARD_TENANT_ID, PrivateKeyBytes,
    RingIngressRemoteSigner, ServiceAuthMode, TenantQuotaMode, TenantRecord, TenantRegistry,
    build_tls13_server_cert_verify_payload,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{LeaderTerm, TenantId};

const ADMIN_KEY: &str = "router-token-admin-key-01";
const TENANT_A: u64 = 10;
const TENANT_B: u64 = 20;
const KEY_A: &str = "router-token-tenant-a-key";
const KEY_B: &str = "router-token-tenant-b-key";

fn http_req(
    addr: SocketAddr,
    token: Option<&str>,
    method: &str,
    path: &str,
    body: &str,
) -> (u16, String) {
    let mut s = TcpStream::connect(addr).expect("connect api");
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let auth = match token {
        Some(t) => format!("Authorization: Bearer {t}\r\n"),
        None => String::new(),
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Accept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    let (head, resp_body) = raw.split_once("\r\n\r\n").expect("http response");
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u16>()
        .unwrap();
    (status, resp_body.to_owned())
}

fn json_str(body: &str, key: &str) -> Option<String> {
    let needle = format!(r#""{key}":"#);
    let start = body.find(&needle)? + needle.len();
    let rest = body[start..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn gen_p256_pkcs8() -> Vec<u8> {
    let rng = SystemRandom::new();
    EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
        .expect("generate p256 pkcs8")
        .as_ref()
        .to_vec()
}

fn b64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn sign_body(hostname: &str, tenant_id: u64, cert_id: u64) -> String {
    let payload = build_tls13_server_cert_verify_payload(&[0x42u8; 32]).expect("tls13 payload");
    let payload_b64 = b64_encode(&payload);
    format!(
        r#"{{"hostname":"{hostname}","tenant_id":{tenant_id},"cert_id":{cert_id},"scheme":"ecdsa_p256_sha256","payload_b64":"{payload_b64}"}}"#
    )
}

fn pool(service_id: &str, tid: TenantId) -> IngressTarget {
    IngressTarget::ReplicaPool {
        service_id: service_id.into(),
        tenant_id: tid,
        network_id: tid,
        balancing_policy: BalancingPolicy::RoundRobin,
        scale_from_zero: false,
        drain_timeout_ms: 1_000,
        replicas: Vec::new(),
        auth_mode: ServiceAuthMode::BearerToken,
    }
}

fn verify_domain(ingress: &IngressDirectory, tid: TenantId, host: &str) {
    let rec = ingress.register_custom_domain(tid, host).unwrap();
    let DomainOwnership::PendingOwnership { txt_token } = rec.ownership else {
        panic!("expected pending ownership");
    };
    ingress
        .verify_custom_domain(tid, true, host, &txt_token)
        .unwrap();
}

fn start_stack() -> ApiServer {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    for (tid, key) in [(TENANT_A, KEY_A), (TENANT_B, KEY_B)] {
        tenants
            .create_tenant(TenantRecord::new(
                tid,
                format!("tenant-{tid}"),
                TenantQuotaMode::HomeShard,
            ))
            .unwrap();
        tenants.register_api_key(tid, "k", key).unwrap();
    }

    let ingress = IngressDirectory::new("apps.rvisor.local").unwrap();
    let certs = CertificateKeySource::new();

    // Shared platform wildcard cert (tenant 0, cert_id 1).
    certs
        .store_wildcard_certificate(
            1,
            "apps.rvisor.local",
            "-----BEGIN CERTIFICATE-----\nWILD\n-----END CERTIFICATE-----\n".into(),
            PrivateKeyBytes::new(gen_p256_pkcs8()),
            None,
        )
        .unwrap();

    // Custom domain for tenant A / svc-a (cert_id 101).
    verify_domain(&ingress, TENANT_A, "shop.a.example");
    certs
        .store_verified_custom_cert(
            &ingress,
            TENANT_A,
            101,
            "shop.a.example",
            "-----BEGIN CERTIFICATE-----\nA\n-----END CERTIFICATE-----\n".into(),
            PrivateKeyBytes::new(gen_p256_pkcs8()),
            None,
        )
        .unwrap();

    // Custom domain for tenant B / svc-b (cert_id 202).
    verify_domain(&ingress, TENANT_B, "shop.b.example");
    certs
        .store_verified_custom_cert(
            &ingress,
            TENANT_B,
            202,
            "shop.b.example",
            "-----BEGIN CERTIFICATE-----\nB\n-----END CERTIFICATE-----\n".into(),
            PrivateKeyBytes::new(gen_p256_pkcs8()),
            None,
        )
        .unwrap();

    // Unverified custom domain for tenant B.
    ingress
        .register_custom_domain(TENANT_B, "pending.b.example")
        .unwrap();

    // Routes:
    // - Tenant A: svc-a on web-a.apps.rvisor.local AND shop.a.example
    // - Tenant A: svc-a2 on web-a2.apps.rvisor.local
    // - Tenant B: svc-b on web-b.apps.rvisor.local AND shop.b.example
    ingress
        .upsert_route(
            TENANT_A,
            true,
            "web-a.apps.rvisor.local",
            ExposureMode::SharedProxy,
            pool("svc-a", TENANT_A),
            None,
        )
        .unwrap();
    ingress
        .upsert_route(
            TENANT_A,
            true,
            "shop.a.example",
            ExposureMode::DedicatedUrl,
            pool("svc-a", TENANT_A),
            Some(101),
        )
        .unwrap();
    ingress
        .upsert_route(
            TENANT_A,
            true,
            "web-a2.apps.rvisor.local",
            ExposureMode::SharedProxy,
            pool("svc-a2", TENANT_A),
            None,
        )
        .unwrap();
    ingress
        .upsert_route(
            TENANT_B,
            true,
            "web-b.apps.rvisor.local",
            ExposureMode::SharedProxy,
            pool("svc-b", TENANT_B),
            None,
        )
        .unwrap();
    ingress
        .upsert_route(
            TENANT_B,
            true,
            "shop.b.example",
            ExposureMode::DedicatedUrl,
            pool("svc-b", TENANT_B),
            Some(202),
        )
        .unwrap();

    let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
        .with_api_key(Some(ADMIN_KEY.to_owned()))
        .with_tenants(tenants)
        .with_ingress(ingress)
        .with_certs(certs)
        .with_ingress_remote_signer(Arc::new(RingIngressRemoteSigner::new()));
    ApiServer::start(cfg).expect("start api")
}

#[test]
fn scoped_router_token_allows_only_its_tenant_and_service_on_the_three_routes() {
    let api = start_stack();
    let addr = api.local_addr();

    // Tenant cannot mint router tokens (admin-only).
    let (st, _) = http_req(
        addr,
        Some(KEY_A),
        "POST",
        "/v1/internal/services/svc-a/router-tokens",
        "{}",
    );
    assert_eq!(st, 403);

    // Admin minting with wrong explicit tenant_id is rejected (409).
    let (st, _) = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/services/svc-a/router-tokens",
        r#"{"tenant_id":20}"#,
    );
    assert_eq!(st, 409);

    // Admin mints a scoped router token for (TENANT_A, svc-a).
    let (st, body) = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/services/svc-a/router-tokens",
        r#"{"label":"router-a"}"#,
    );
    assert_eq!(st, 201, "{body}");
    let router_tok = json_str(&body, "token").expect("token in issue response");
    let token_id = json_str(&body, "token_id").expect("token_id in issue response");
    assert!(router_tok.starts_with("rvrt_"), "{router_tok}");

    // Listing exposes metadata only (never the plaintext secret).
    let (st, list_body) = http_req(
        addr,
        Some(ADMIN_KEY),
        "GET",
        "/v1/internal/services/svc-a/router-tokens",
        "",
    );
    assert_eq!(st, 200, "{list_body}");
    assert!(list_body.contains(&token_id), "{list_body}");
    assert!(!list_body.contains(&router_tok), "plaintext leaked");

    // 1. GET /v1/internal/ingress/service-auth?service_id=
    let (st, body) = http_req(
        addr,
        Some(&router_tok),
        "GET",
        "/v1/internal/ingress/service-auth?service_id=svc-a",
        "",
    );
    assert_eq!(st, 200, "{body}");
    assert!(body.contains(r#""service_id":"svc-a""#), "{body}");

    // Same tenant, other service -> 403; other tenant -> 403; unknown service -> 403 (identical).
    let mut denied_bodies = Vec::new();
    for other in ["svc-a2", "svc-b", "nonexistent-svc"] {
        let (st, b) = http_req(
            addr,
            Some(&router_tok),
            "GET",
            &format!("/v1/internal/ingress/service-auth?service_id={other}"),
            "",
        );
        assert_eq!(st, 403, "service-auth {other}: {b}");
        denied_bodies.push(b);
    }
    denied_bodies.dedup();
    assert_eq!(
        denied_bodies.len(),
        1,
        "foreign and unknown services must return identical 403 bodies: {denied_bodies:?}"
    );

    // 2. GET /v1/ingress/lookup?host=
    for own_host in ["web-a.apps.rvisor.local", "shop.a.example"] {
        let (st, b) = http_req(
            addr,
            Some(&router_tok),
            "GET",
            &format!("/v1/ingress/lookup?host={own_host}"),
            "",
        );
        assert_eq!(st, 200, "lookup {own_host}: {b}");
    }
    // Other service of same tenant, other tenant's hosts, unverified domain, reserved, unknown -> 403 identical.
    let mut lookup_denied = Vec::new();
    for other_host in [
        "web-a2.apps.rvisor.local",
        "web-b.apps.rvisor.local",
        "shop.b.example",
        "pending.b.example",
        "api.rvisor.local",
        "does-not-exist.apps.rvisor.local",
    ] {
        let (st, b) = http_req(
            addr,
            Some(&router_tok),
            "GET",
            &format!("/v1/ingress/lookup?host={other_host}"),
            "",
        );
        assert_eq!(st, 403, "lookup {other_host}: {b}");
        lookup_denied.push(b);
    }
    lookup_denied.dedup();
    assert_eq!(
        lookup_denied.len(),
        1,
        "out-of-scope lookups must not leak domain state: {lookup_denied:?}"
    );

    // 3. POST /v1/internal/ingress/sign
    // Own custom domain + own cert -> 200.
    let (st, b) = http_req(
        addr,
        Some(&router_tok),
        "POST",
        "/v1/internal/ingress/sign",
        &sign_body("shop.a.example", TENANT_A, 101),
    );
    assert_eq!(st, 200, "sign custom domain: {b}");
    // Own platform wildcard host with tenant A or wildcard tenant 0 -> 200.
    for tid in [TENANT_A, PLATFORM_WILDCARD_TENANT_ID] {
        let (st, b) = http_req(
            addr,
            Some(&router_tok),
            "POST",
            "/v1/internal/ingress/sign",
            &sign_body("web-a.apps.rvisor.local", tid, 1),
        );
        assert_eq!(st, 200, "sign wildcard tid={tid}: {b}");
    }
    // Cross-service, cross-tenant, wrong cert_id, wrong tenant_id, unknown host -> all 403.
    let bad_signs = [
        ("web-a2.apps.rvisor.local", TENANT_A, 1),
        ("web-b.apps.rvisor.local", TENANT_B, 1),
        ("web-b.apps.rvisor.local", PLATFORM_WILDCARD_TENANT_ID, 1),
        ("shop.b.example", TENANT_B, 202),
        ("shop.a.example", TENANT_B, 101),
        ("shop.a.example", TENANT_A, 202),
        ("web-a.apps.rvisor.local", TENANT_A, 999),
        ("pending.b.example", TENANT_B, 202),
        ("ghost.apps.rvisor.local", TENANT_A, 1),
    ];
    for (host, tid, cid) in bad_signs {
        let (st, b) = http_req(
            addr,
            Some(&router_tok),
            "POST",
            "/v1/internal/ingress/sign",
            &sign_body(host, tid, cid),
        );
        assert_eq!(st, 403, "sign ({host}, {tid}, {cid}): {b}");
    }

    // 4. Every non-whitelisted route returns 403 (never 200/404/etc.).
    let forbidden_routes = [
        (
            "POST",
            "/v1/internal/ingress/certs/fetch",
            r#"{"hostname":"shop.a.example","tenant_id":10,"cert_id":101}"#,
        ),
        (
            "POST",
            "/v1/internal/ingress/service-auth/verify",
            r#"{"service_id":"svc-a","token":"x"}"#,
        ),
        (
            "POST",
            "/v1/internal/ingress/wakeup",
            r#"{"service_id":"svc-a"}"#,
        ),
        ("GET", "/v1/internal/aliases?network_id=1&alias=a", ""),
        ("GET", "/v1/sandboxes", ""),
        ("POST", "/v1/sandboxes", "{}"),
        ("GET", "/v1/workers", ""),
        ("GET", "/v1/tenants", ""),
        ("GET", "/v1/ingress/certs", ""),
        ("POST", "/v1/internal/services/svc-a/router-tokens", "{}"),
        ("GET", "/v1/frontend/sandboxes", ""),
    ];
    for (method, path, req_body) in forbidden_routes {
        let (st, b) = http_req(addr, Some(&router_tok), method, path, req_body);
        assert_eq!(st, 403, "{method} {path}: {b}");
    }

    // 5. Host reassigned away from svc-a -> immediately 403 on lookup and sign.
    api.ingress()
        .upsert_route(
            TENANT_A,
            true,
            "web-a.apps.rvisor.local",
            ExposureMode::SharedProxy,
            pool("svc-a2", TENANT_A),
            None,
        )
        .unwrap();
    let (st, b) = http_req(
        addr,
        Some(&router_tok),
        "GET",
        "/v1/ingress/lookup?host=web-a.apps.rvisor.local",
        "",
    );
    assert_eq!(st, 403, "reassigned host lookup: {b}");
    let (st, b) = http_req(
        addr,
        Some(&router_tok),
        "POST",
        "/v1/internal/ingress/sign",
        &sign_body("web-a.apps.rvisor.local", TENANT_A, 1),
    );
    assert_eq!(st, 403, "reassigned host sign: {b}");

    // 6. Revoking the token makes all three routes return 401.
    let (st, b) = http_req(
        addr,
        Some(ADMIN_KEY),
        "DELETE",
        &format!("/v1/internal/services/svc-a/router-tokens/{token_id}"),
        "",
    );
    assert_eq!(st, 200, "revoke: {b}");
    let (st, _) = http_req(
        addr,
        Some(&router_tok),
        "GET",
        "/v1/internal/ingress/service-auth?service_id=svc-a",
        "",
    );
    assert_eq!(st, 401);
    let (st, _) = http_req(
        addr,
        Some(&router_tok),
        "GET",
        "/v1/ingress/lookup?host=shop.a.example",
        "",
    );
    assert_eq!(st, 401);
    let (st, _) = http_req(
        addr,
        Some(&router_tok),
        "POST",
        "/v1/internal/ingress/sign",
        &sign_body("shop.a.example", TENANT_A, 101),
    );
    assert_eq!(st, 401);
}

#[test]
fn deleting_all_routes_of_a_service_revokes_its_scoped_router_tokens() {
    let api = start_stack();
    let addr = api.local_addr();

    let (st, body) = http_req(
        addr,
        Some(ADMIN_KEY),
        "POST",
        "/v1/internal/services/svc-a2/router-tokens",
        "{}",
    );
    assert_eq!(st, 201, "{body}");
    let tok = json_str(&body, "token").expect("token");

    let (st, _) = http_req(
        addr,
        Some(&tok),
        "GET",
        "/v1/ingress/lookup?host=web-a2.apps.rvisor.local",
        "",
    );
    assert_eq!(st, 200);

    // Delete svc-a2's only route via the HTTP API.
    let (st, b) = http_req(
        addr,
        Some(ADMIN_KEY),
        "DELETE",
        "/v1/ingress/routes?host=web-a2.apps.rvisor.local&tenant_id=10",
        "",
    );
    assert_eq!(st, 200, "delete route: {b}");

    // Router token was automatically revoked (401, not 403/200).
    let (st, _) = http_req(
        addr,
        Some(&tok),
        "GET",
        "/v1/internal/ingress/service-auth?service_id=svc-a2",
        "",
    );
    assert_eq!(st, 401);
}
