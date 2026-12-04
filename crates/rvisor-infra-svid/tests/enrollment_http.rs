#![forbid(unsafe_code)]

//! End-to-end integration tests for [`EnrollmentHttpServer`] over live loopback TCP and mTLS 1.3.

use std::fs;
use std::io::{BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rvisor_common::http1::{HttpLimits, HttpRequest, HttpResponse, read_response, write_request};
use rvisor_common::json::{as_object, parse_slice, req_object, req_str};
use rvisor_infra_svid::{
    ControlPlaneEndpoints, DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS,
    DEFAULT_ROOT_TTL_SECS, EnrollmentConfig, EnrollmentHttpConfig, EnrollmentHttpServer,
    JOIN_TOKEN_PREFIX, JoinTokenStore, RevocationEntry, RevocationReason, RevocationStore,
    RevocationTarget, RotatingSvidStore, ServiceMtlsClientConfig, ServiceMtlsConnector,
    ServiceMtlsListener, ServiceMtlsServerConfig, SvidId, SvidPemPaths, SvidRole, SvidRoleKind,
    TwoLoopAuthority, WorkerEnrollmentService, load_svid_from_pem_files, now_unix_secs,
};

fn send_http<S: Read + Write>(mut stream: S, req: &HttpRequest) -> HttpResponse {
    write_request(&mut stream, req).expect("write HTTP request");
    let mut reader = BufReader::new(&mut stream);
    read_response(&mut reader, &HttpLimits::default()).expect("read HTTP response")
}

#[test]
fn live_tcp_and_mtls_enrollment_renew_and_revocation_e2e() {
    let now = now_unix_secs();
    let trust_domain = "rvisor.e2e";
    let authority = TwoLoopAuthority::new(
        trust_domain,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap authority");

    let bundle_store = authority.trust_bundle_store();

    // Mint server leaf SVID for the control-plane mTLS renewal listener.
    let server_svid_id =
        SvidId::from_role(trust_domain, &SvidRole::api("us-west", "enroll-1")).unwrap();
    let server_leaf = authority
        .issue_leaf(&server_svid_id, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("issue server leaf");
    let server_resolver = Arc::new(RotatingSvidStore::new(&server_leaf).expect("server resolver"));

    let mtls_listener = ServiceMtlsListener::bind(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        ServiceMtlsServerConfig::new(
            trust_domain,
            "us-west",
            vec![SvidRoleKind::Worker, SvidRoleKind::Api],
            server_resolver,
            bundle_store,
        )
        .with_handshake_timeout(Some(Duration::from_secs(5))),
    )
    .expect("bind mTLS listener");

    let revocations = Arc::new(RevocationStore::new(trust_domain));
    let tokens = Arc::new(JoinTokenStore::new());
    let service = Arc::new(WorkerEnrollmentService::new(
        Arc::new(RwLock::new(authority)),
        tokens,
        Arc::clone(&revocations),
        None,
        EnrollmentConfig::new(
            "us-west",
            ControlPlaneEndpoints {
                api_internal_url: "https://api.rvisor.e2e:8443".into(),
                scheduler_addr: "10.0.0.10:7001".into(),
                edge_addr: Some("10.0.0.11:7002".into()),
                data_addr: Some("10.0.0.12:7003".into()),
                registry_addr: Some("10.0.0.13:7004".into()),
                volume_addr: Some("10.0.0.14:7005".into()),
            },
        ),
    ));

    let http_cfg = EnrollmentHttpConfig::default().with_admin_bearer_token("e2e-admin-secret");
    let server = EnrollmentHttpServer::bind(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        Some(mtls_listener),
        Arc::clone(&service),
        http_cfg,
    )
    .expect("start enrollment server");
    let plain_addr = server.plain_addr();
    let mtls_addr = server.mtls_addr().expect("mTLS addr");

    // 1. Mint a single-use join token via admin bearer auth.
    let mut mint_req = HttpRequest::new("POST", "/v1/join-tokens");
    mint_req.headers.push((
        "Authorization".to_owned(),
        "Bearer e2e-admin-secret".to_owned(),
    ));
    mint_req
        .headers
        .push(("Content-Type".to_owned(), "application/json".to_owned()));
    mint_req.body =
        br#"{"ttl_secs":300,"max_uses":1,"region":"us-west","az":"us-west-1a"}"#.to_vec();

    let mint_resp = send_http(TcpStream::connect(plain_addr).unwrap(), &mint_req);
    assert_eq!(mint_resp.status, 201);
    let mint_json = parse_slice(&mint_resp.body, 8192).unwrap();
    let mint_obj = as_object(&mint_json).unwrap();
    let join_token = req_str(mint_obj, "token").unwrap().to_owned();
    assert!(join_token.starts_with(JOIN_TOKEN_PREFIX));

    // 2. Fetch trust bundle over GET /v1/trust-bundle.
    let bundle_resp = send_http(
        TcpStream::connect(plain_addr).unwrap(),
        &HttpRequest::new("GET", "/v1/trust-bundle"),
    );
    assert_eq!(bundle_resp.status, 200);
    assert_eq!(
        bundle_resp.header("content-type"),
        Some("application/x-pem-file")
    );
    let exported_bundle_pem = String::from_utf8(bundle_resp.body).unwrap();
    assert!(exported_bundle_pem.contains("BEGIN CERTIFICATE"));

    // 3. Enroll worker using the single-use join token.
    let mut enroll_req = HttpRequest::new("POST", "/v1/enroll");
    enroll_req
        .headers
        .push(("Content-Type".to_owned(), "application/json".to_owned()));
    enroll_req.body = format!(
        r#"{{"join_token":"{join_token}","region":"us-west","az":"us-west-1a","spot":false}}"#
    )
    .into_bytes();

    let enroll_resp = send_http(TcpStream::connect(plain_addr).unwrap(), &enroll_req);
    assert_eq!(enroll_resp.status, 200);
    let enroll_json = parse_slice(&enroll_resp.body, 64 * 1024).unwrap();
    let enroll_obj = as_object(&enroll_json).unwrap();
    assert_eq!(
        req_str(enroll_obj, "version").unwrap(),
        env!("CARGO_PKG_VERSION")
    );
    let worker_id = req_str(enroll_obj, "worker_id").unwrap().to_owned();
    assert!(worker_id.starts_with("worker-"));
    let spiffe_uri = req_str(enroll_obj, "spiffe_uri").unwrap().to_owned();
    let svid_cert_pem = req_str(enroll_obj, "svid_cert_pem").unwrap().to_owned();
    let svid_key_pem = req_str(enroll_obj, "svid_key_pem").unwrap().to_owned();
    let trust_bundle_pem = req_str(enroll_obj, "trust_bundle_pem").unwrap().to_owned();
    assert_eq!(trust_bundle_pem, exported_bundle_pem);
    let cp_obj = req_object(enroll_obj, "control_plane").unwrap();
    assert_eq!(req_str(cp_obj, "scheduler_addr").unwrap(), "10.0.0.10:7001");

    // 4. Verify the issued leaf SVID against the exported trust bundle via on-disk PEM loader.
    let tmp = tempfile::tempdir().expect("tempdir");
    let cert_path = tmp.path().join("svid.pem");
    let key_path = tmp.path().join("svid-key.pem");
    let bundle_path = tmp.path().join("trust-bundle.pem");
    fs::write(&cert_path, &svid_cert_pem).unwrap();
    fs::write(&key_path, &svid_key_pem).unwrap();
    fs::write(&bundle_path, &exported_bundle_pem).unwrap();

    let loaded = load_svid_from_pem_files(&SvidPemPaths::new(
        &cert_path,
        &key_path,
        &bundle_path,
        trust_domain,
    ))
    .expect("verify enrolled SVID PEMs against exported trust bundle");
    assert_eq!(loaded.svid_id.to_spiffe_uri(), spiffe_uri);

    // 5. Replaying the single-use join token is rejected with 401.
    let replay_resp = send_http(TcpStream::connect(plain_addr).unwrap(), &enroll_req);
    assert_eq!(replay_resp.status, 401);

    // 6. Plain-TCP renewal is rejected with 401.
    let plain_renew = send_http(
        TcpStream::connect(plain_addr).unwrap(),
        &HttpRequest::new("POST", "/v1/renew"),
    );
    assert_eq!(plain_renew.status, 401);

    // 7. Authenticated mTLS renewal succeeds and returns a freshly minted certificate.
    let connector = ServiceMtlsConnector::new(ServiceMtlsClientConfig::new(
        trust_domain,
        Some("us-west".into()),
        vec![SvidRoleKind::Api],
        loaded.resolver,
        loaded.trust_bundle,
    ))
    .expect("build mTLS connector");

    let (mtls_stream, server_peer) = connector.connect(mtls_addr).expect("connect mTLS renew");
    assert_eq!(server_peer.role_kind, SvidRoleKind::Api);
    let renew_resp = send_http(
        mtls_stream,
        &HttpRequest::new("POST", "/internal/v1/workers/svid/renew"),
    );
    assert_eq!(renew_resp.status, 200);
    let renew_json = parse_slice(&renew_resp.body, 64 * 1024).unwrap();
    let renew_obj = as_object(&renew_json).unwrap();
    assert_eq!(req_str(renew_obj, "worker_id").unwrap(), worker_id);
    assert_eq!(req_str(renew_obj, "spiffe_uri").unwrap(), spiffe_uri);
    let renewed_cert_pem = req_str(renew_obj, "svid_cert_pem").unwrap();
    assert!(renewed_cert_pem.contains("BEGIN CERTIFICATE"));
    assert_ne!(renewed_cert_pem, svid_cert_pem);

    // 8. Revoking the worker's SPIFFE identity causes subsequent mTLS renewals to return 403.
    revocations.revoke_local(RevocationEntry {
        target: RevocationTarget::SpiffeUri(spiffe_uri),
        reason: RevocationReason::WorkerReclaimed,
        revoked_at_unix_secs: u64::try_from(now).unwrap_or(0),
        expires_at_unix_secs: None,
    });

    let (mtls_stream_2, _) = connector
        .connect(mtls_addr)
        .expect("connect mTLS renew after revocation");
    let revoked_resp = send_http(mtls_stream_2, &HttpRequest::new("POST", "/v1/renew"));
    assert_eq!(revoked_resp.status, 403);
}
