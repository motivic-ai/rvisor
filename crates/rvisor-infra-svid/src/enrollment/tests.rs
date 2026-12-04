//! Unit tests for join tokens, `WorkerEnrollmentService`, and HTTP routing/auth.

use std::sync::{Arc, RwLock};

use rvisor_common::clock::ManualClock;
use rvisor_common::http1::HttpRequest;
use rvisor_common::json::{as_object, parse_slice, req_str};

use crate::attest::{AttestorRegistry, StaticTokenAttestor};
use crate::ca::{DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_ROOT_TTL_SECS, TwoLoopAuthority};
use crate::identity::{SvidId, SvidRole};
use crate::revocation::{RevocationEntry, RevocationReason, RevocationStore, RevocationTarget};

use super::http::{EnrollmentHttpConfig, handle_http_request};
use super::service::{
    AttestationPayload, ControlPlaneEndpoints, EnrollRequest, EnrollmentConfig, EnrollmentError,
    WorkerEnrollmentService,
};
use super::tokens::{
    JOIN_TOKEN_PREFIX, JoinTokenClaim, JoinTokenError, JoinTokenSpec, JoinTokenStore,
};

const NOW_SECS: u64 = 1_750_000_000;

fn test_service(attestors: Option<Arc<AttestorRegistry>>) -> WorkerEnrollmentService {
    let auth = TwoLoopAuthority::new(
        "rvisor.test",
        NOW_SECS as i64,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("create authority");
    let tokens = Arc::new(JoinTokenStore::new());
    let revocations = Arc::new(RevocationStore::new("rvisor.test"));
    let cfg = EnrollmentConfig::new(
        "us-west",
        ControlPlaneEndpoints {
            api_internal_url: "https://api.rvisor.test:8443".into(),
            scheduler_addr: "sched.rvisor.test:7001".into(),
            edge_addr: Some("edge.rvisor.test:7002".into()),
            data_addr: Some("data.rvisor.test:7003".into()),
            registry_addr: Some("reg.rvisor.test:7004".into()),
            volume_addr: Some("vol.rvisor.test:7005".into()),
        },
    );
    WorkerEnrollmentService::new(
        Arc::new(RwLock::new(auth)),
        tokens,
        revocations,
        attestors,
        cfg,
    )
}

#[test]
fn join_token_mint_consume_exhaust_and_redact() {
    let store = JoinTokenStore::new();
    let issued = store
        .mint(
            JoinTokenSpec::default()
                .with_ttl_secs(120)
                .with_region("us-west")
                .with_az("us-west-1a")
                .with_spot_only(true),
            NOW_SECS,
        )
        .expect("mint token");

    assert!(issued.token.starts_with(JOIN_TOKEN_PREFIX));
    assert!(issued.token_id.starts_with("tok-"));
    assert_eq!(issued.expires_at_unix_secs, NOW_SECS + 120);
    assert!(!format!("{issued:?}").contains(&issued.token));

    // Constraint mismatch fails without consuming remaining uses.
    let bad_region = store.consume(
        &issued.token,
        &JoinTokenClaim {
            region: Some("eu-west".into()),
            az: Some("us-west-1a".into()),
            spot: Some(true),
        },
        NOW_SECS + 1,
    );
    assert!(matches!(
        bad_region,
        Err(JoinTokenError::ConstraintMismatch {
            field: "region",
            ..
        })
    ));

    let bad_spot = store.consume(
        &issued.token,
        &JoinTokenClaim {
            region: Some("us-west".into()),
            az: Some("us-west-1a".into()),
            spot: Some(false),
        },
        NOW_SECS + 1,
    );
    assert!(matches!(
        bad_spot,
        Err(JoinTokenError::ConstraintMismatch { field: "spot", .. })
    ));

    // Matching claim consumes the single use.
    let rec = store
        .consume(
            &issued.token,
            &JoinTokenClaim {
                region: Some("us-west".into()),
                az: Some("us-west-1a".into()),
                spot: Some(true),
            },
            NOW_SECS + 10,
        )
        .expect("consume token");
    assert_eq!(rec.remaining_uses, 0);

    // Replay is rejected as exhausted.
    let replay = store.consume(
        &issued.token,
        &JoinTokenClaim {
            region: Some("us-west".into()),
            az: Some("us-west-1a".into()),
            spot: Some(true),
        },
        NOW_SECS + 11,
    );
    assert_eq!(replay, Err(JoinTokenError::Exhausted));
}

#[test]
fn join_token_expiry_revocation_and_capacity_pruning() {
    let store = JoinTokenStore::with_limits(10, 600, 2);

    // Out-of-bounds TTL rejected.
    assert!(matches!(
        store.mint(JoinTokenSpec::default().with_ttl_secs(5), NOW_SECS),
        Err(JoinTokenError::InvalidSpec(_))
    ));
    assert!(matches!(
        store.mint(JoinTokenSpec::default().with_max_uses(0), NOW_SECS),
        Err(JoinTokenError::InvalidSpec(_))
    ));

    let t1 = store
        .mint(JoinTokenSpec::default().with_ttl_secs(30), NOW_SECS)
        .expect("mint t1");
    let t2 = store
        .mint(JoinTokenSpec::default().with_ttl_secs(60), NOW_SECS)
        .expect("mint t2");

    // Store is full at capacity 2.
    assert_eq!(
        store.mint(JoinTokenSpec::default().with_ttl_secs(30), NOW_SECS),
        Err(JoinTokenError::CapacityExceeded { max: 2 })
    );

    // Revoking t2 blocks consumption immediately.
    store.revoke(&t2.token_id).expect("revoke t2");
    assert_eq!(
        store.consume(&t2.token, &JoinTokenClaim::default(), NOW_SECS + 1),
        Err(JoinTokenError::Revoked)
    );

    // Expiry is fail-closed at exact boundary `now >= expires_at`.
    assert_eq!(
        store.consume(&t1.token, &JoinTokenClaim::default(), NOW_SECS + 30),
        Err(JoinTokenError::Expired)
    );

    // Minting after t1 expires prunes expired tokens and succeeds.
    let t3 = store
        .mint(JoinTokenSpec::default().with_ttl_secs(30), NOW_SECS + 30)
        .expect("mint t3 after prune");
    assert!(t3.token.starts_with(JOIN_TOKEN_PREFIX));
    assert_eq!(store.len(), 2);
}

#[test]
fn service_enroll_renew_and_revocation_flow() {
    let svc = test_service(None);
    let issued = svc
        .mint_join_token(JoinTokenSpec::default().with_region("us-west"), NOW_SECS)
        .expect("mint");

    let enrolled = svc
        .enroll(
            &EnrollRequest {
                join_token: Some(issued.token),
                region: Some("us-west".into()),
                ..EnrollRequest::default()
            },
            NOW_SECS + 5,
        )
        .expect("enroll");

    assert!(enrolled.worker_id.starts_with("worker-"));
    assert_eq!(
        enrolled.spiffe_uri,
        format!(
            "spiffe://rvisor.test/region/us-west/worker/{}",
            enrolled.worker_id
        )
    );
    assert!(enrolled.svid_cert_pem.contains("BEGIN CERTIFICATE"));
    assert!(enrolled.svid_key_pem.contains("BEGIN PRIVATE KEY"));
    assert_eq!(enrolled.trust_bundle_pem, svc.trust_bundle_pem());
    assert!(!format!("{enrolled:?}").contains(&enrolled.svid_key_pem));

    // Renew with Worker SVID succeeds.
    let worker_svid = SvidId::parse_spiffe_uri(&enrolled.spiffe_uri).expect("parse spiffe");
    let renewed = svc.renew(&worker_svid, NOW_SECS + 100).expect("renew");
    assert_eq!(renewed.worker_id, enrolled.worker_id);
    assert_ne!(renewed.svid_cert_pem, enrolled.svid_cert_pem);

    // Non-worker role is rejected on renew.
    let api_svid = SvidId::from_role("rvisor.test", &SvidRole::api("us-west", "api-1")).unwrap();
    assert!(matches!(
        svc.renew(&api_svid, NOW_SECS + 100),
        Err(EnrollmentError::Forbidden(_))
    ));

    // Revoking the worker blocks subsequent renewals.
    svc.revocations().revoke_local(RevocationEntry {
        target: RevocationTarget::SpiffeUri(enrolled.spiffe_uri.clone()),
        reason: RevocationReason::AdminEviction,
        revoked_at_unix_secs: NOW_SECS + 101,
        expires_at_unix_secs: None,
    });
    assert!(matches!(
        svc.renew(&worker_svid, NOW_SECS + 102),
        Err(EnrollmentError::Revoked(_))
    ));
}

#[test]
fn service_enroll_via_attestation_registry() {
    let attestor = Arc::new(StaticTokenAttestor::new().with_clock(|| NOW_SECS as i64));
    let expected_svid =
        SvidId::from_role("rvisor.test", &SvidRole::worker("eu-central", "node-abc")).unwrap();
    attestor.add_token(b"cloud-attest-proof", expected_svid, None, true);

    let mut registry = AttestorRegistry::new();
    registry.register(attestor);

    let svc = test_service(Some(Arc::new(registry)));
    let resp = svc
        .enroll(
            &EnrollRequest {
                attestation: Some(AttestationPayload {
                    provider: "static-token".into(),
                    evidence: b"cloud-attest-proof".to_vec(),
                }),
                region: Some("eu-central".into()),
                ..EnrollRequest::default()
            },
            NOW_SECS,
        )
        .expect("enroll via attestation");

    assert_eq!(resp.worker_id, "node-abc");
    assert_eq!(
        resp.spiffe_uri,
        "spiffe://rvisor.test/region/eu-central/worker/node-abc"
    );
}

#[test]
fn http_routing_and_auth_enforcement() {
    let svc = test_service(None);
    let clock = Arc::new(ManualClock::new(NOW_SECS * 1000));
    let cfg = EnrollmentHttpConfig::default()
        .with_admin_bearer_token("secret-admin-key")
        .with_clock(clock);

    // Unauthenticated join-token minting is rejected with 401.
    let unauth_mint = HttpRequest::new("POST", "/v1/join-tokens");
    let resp = handle_http_request(&svc, &cfg, &unauth_mint, None);
    assert_eq!(resp.status, 401);

    // Worker mTLS peer cannot mint join tokens (403).
    let worker_svid =
        SvidId::from_role("rvisor.test", &SvidRole::worker("us-west", "w-1")).unwrap();
    let resp = handle_http_request(&svc, &cfg, &unauth_mint, Some(&worker_svid));
    assert_eq!(resp.status, 403);

    // Control-plane mTLS peer (Api) can mint join tokens (201).
    let api_svid = SvidId::from_role("rvisor.test", &SvidRole::api("us-west", "api-1")).unwrap();
    let resp = handle_http_request(&svc, &cfg, &unauth_mint, Some(&api_svid));
    assert_eq!(resp.status, 201);
    let val = parse_slice(&resp.body, 4096).expect("parse mint json");
    let obj = as_object(&val).expect("mint obj");
    let tok = req_str(obj, "token").expect("token field");
    assert!(tok.starts_with(JOIN_TOKEN_PREFIX));

    // Admin bearer token also authorizes minting (201).
    let mut bearer_mint = HttpRequest::new("POST", "/internal/v1/workers/join-tokens");
    bearer_mint.headers.push((
        "Authorization".to_owned(),
        "Bearer secret-admin-key".to_owned(),
    ));
    let resp = handle_http_request(&svc, &cfg, &bearer_mint, None);
    assert_eq!(resp.status, 201);

    // Plain-HTTP renew without mTLS peer is rejected with 401.
    let renew_req = HttpRequest::new("POST", "/v1/renew");
    let resp = handle_http_request(&svc, &cfg, &renew_req, None);
    assert_eq!(resp.status, 401);

    // Trust bundle export returns PEM with application/x-pem-file.
    let bundle_req = HttpRequest::new("GET", "/v1/trust-bundle");
    let resp = handle_http_request(&svc, &cfg, &bundle_req, None);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("content-type"), Some("application/x-pem-file"));
    assert_eq!(
        std::str::from_utf8(&resp.body).unwrap(),
        svc.trust_bundle_pem()
    );

    // Unknown route -> 404; wrong method -> 405.
    assert_eq!(
        handle_http_request(&svc, &cfg, &HttpRequest::new("GET", "/nope"), None).status,
        404
    );
    assert_eq!(
        handle_http_request(&svc, &cfg, &HttpRequest::new("GET", "/v1/enroll"), None).status,
        405
    );

    // Empty admin_bearer_token must fail closed (401).
    let empty_cfg = EnrollmentHttpConfig::default().with_admin_bearer_token("");
    let mut empty_auth_req = HttpRequest::new("POST", "/v1/join-tokens");
    empty_auth_req
        .headers
        .push(("Authorization".to_owned(), "Bearer ".to_owned()));
    assert_eq!(
        handle_http_request(&svc, &empty_cfg, &empty_auth_req, None).status,
        401
    );

    // Control-plane mTLS SVID from wrong trust domain -> 403.
    let wrong_td = SvidId::from_role("evil.other", &SvidRole::api("us-west", "api-1")).unwrap();
    assert_eq!(
        handle_http_request(
            &svc,
            &cfg,
            &HttpRequest::new("POST", "/v1/join-tokens"),
            Some(&wrong_td),
        )
        .status,
        403
    );

    // Revoked control-plane mTLS SVID -> 403.
    let api_svid =
        SvidId::from_role("rvisor.test", &SvidRole::api("us-west", "api-revoked")).unwrap();
    assert_eq!(
        handle_http_request(
            &svc,
            &cfg,
            &HttpRequest::new("POST", "/v1/join-tokens"),
            Some(&api_svid),
        )
        .status,
        201
    );
    svc.revocations().revoke_local(RevocationEntry {
        target: RevocationTarget::SpiffeUri(api_svid.to_spiffe_uri()),
        reason: RevocationReason::KeyCompromise,
        revoked_at_unix_secs: 1_000,
        expires_at_unix_secs: None,
    });
    assert_eq!(
        handle_http_request(
            &svc,
            &cfg,
            &HttpRequest::new("POST", "/v1/join-tokens"),
            Some(&api_svid),
        )
        .status,
        403
    );
}
