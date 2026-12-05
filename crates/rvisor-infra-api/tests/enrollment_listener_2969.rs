#![forbid(unsafe_code)]

//! End-to-end integration test for mounting `EnrollmentHttpServer` inside `rvisor-infra-api`
//! (`#2969`): admin bearer auth on `POST /v1/join-tokens`, single-use `rvjt_*` enrollment and
//! replay rejection on `POST /v1/enroll`, mTLS 1.3 worker SVID renewal on `POST /v1/renew`,
//! and clean shutdown via `ApiServer::shutdown`.

use std::fs;
use std::io::{BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rvisor_common::http1::{HttpLimits, HttpRequest, HttpResponse, read_response, write_request};
use rvisor_common::json::{as_object, parse_slice, req_str};
use rvisor_infra_api::{ApiBackend, ApiConfig, ApiEnrollmentConfig, ApiServer};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_infra_svid::{
    ControlPlaneEndpoints, DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_ROOT_TTL_SECS, EnrollmentConfig,
    JOIN_TOKEN_PREFIX, JoinTokenStore, RevocationStore, ServiceMtlsClientConfig,
    ServiceMtlsConnector, SvidPemPaths, SvidRoleKind, TwoLoopAuthority, WorkerEnrollmentService,
    load_svid_from_pem_files, now_unix_secs,
};
use rvisor_protocol::LeaderTerm;

fn send_http<S: Read + Write>(stream: &mut S, req: &HttpRequest) -> HttpResponse {
    write_request(stream, req).expect("write HTTP request");
    let mut reader = BufReader::new(stream);
    read_response(&mut reader, &HttpLimits::default()).expect("read HTTP response")
}

fn send_plain_http(addr: SocketAddr, req: &HttpRequest) -> HttpResponse {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");
    send_http(&mut stream, req)
}

#[test]
fn api_server_enrollment_listener_mint_enroll_replay_and_mtls_renew() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let log_dir = tmp.path().join("log");
    let log = ShardLog::open(&log_dir, 0, LeaderTerm(1)).expect("open shard log");

    let authority = Arc::new(RwLock::new(
        TwoLoopAuthority::new(
            "rvisor.test",
            now_unix_secs(),
            DEFAULT_ROOT_TTL_SECS,
            DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("create TwoLoopAuthority"),
    ));
    let enroll_svc = Arc::new(WorkerEnrollmentService::new(
        authority,
        Arc::new(JoinTokenStore::new()),
        Arc::new(RevocationStore::new("rvisor.test")),
        None,
        EnrollmentConfig::new(
            "us-west",
            ControlPlaneEndpoints {
                api_internal_url: "https://api.rvisor.test:8443".to_owned(),
                scheduler_addr: "127.0.0.1:7001".to_owned(),
                ..ControlPlaneEndpoints::default()
            },
        ),
    ));

    let enroll_cfg =
        ApiEnrollmentConfig::new("127.0.0.1:0".parse().unwrap(), Arc::clone(&enroll_svc))
            .with_mtls_listen("127.0.0.1:0".parse().unwrap());

    let api_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(SharedShardLog::new(log)),
    )
    .with_api_key(Some("admin-enroll-secret".to_owned()))
    .with_enrollment(enroll_cfg);

    let mut server = ApiServer::start(api_cfg).expect("start ApiServer with enrollment");
    let enroll_addr = server.enroll_addr().expect("enroll_addr must be bound");
    let enroll_mtls_addr = server
        .enroll_mtls_addr()
        .expect("enroll_mtls_addr must be bound");

    // 1. POST /v1/join-tokens without auth or with wrong bearer token is rejected (401).
    let unauth_req = HttpRequest::new("POST", "/v1/join-tokens");
    assert_eq!(send_plain_http(enroll_addr, &unauth_req).status, 401);

    let mut wrong_auth = HttpRequest::new("POST", "/v1/join-tokens");
    wrong_auth
        .headers
        .push(("Authorization".to_owned(), "Bearer wrong-token".to_owned()));
    assert_eq!(send_plain_http(enroll_addr, &wrong_auth).status, 401);

    // 2. POST /v1/join-tokens with the API admin key succeeds (201) and mints an `rvjt_*` token.
    let mut mint_req = HttpRequest::new("POST", "/v1/join-tokens");
    mint_req.headers.push((
        "Authorization".to_owned(),
        "Bearer admin-enroll-secret".to_owned(),
    ));
    mint_req.body = br#"{"region":"us-west","ttl_secs":300,"max_uses":1}"#.to_vec();
    let mint_resp = send_plain_http(enroll_addr, &mint_req);
    assert_eq!(mint_resp.status, 201);
    let mint_json = parse_slice(&mint_resp.body, 8192).expect("parse mint response");
    let mint_obj = as_object(&mint_json).expect("mint object");
    let join_token = req_str(mint_obj, "token").expect("join token").to_owned();
    assert!(
        join_token.starts_with(JOIN_TOKEN_PREFIX),
        "expected {JOIN_TOKEN_PREFIX} prefix, got {join_token}"
    );

    // 3. POST /v1/enroll with the minted single-use token returns worker SVID + trust bundle.
    let mut enroll_req = HttpRequest::new("POST", "/v1/enroll");
    enroll_req.body = format!(r#"{{"join_token":"{join_token}","region":"us-west"}}"#).into_bytes();
    let enroll_resp = send_plain_http(enroll_addr, &enroll_req);
    assert_eq!(enroll_resp.status, 200);
    let enroll_json = parse_slice(&enroll_resp.body, 64 * 1024).expect("parse enroll response");
    let enroll_obj = as_object(&enroll_json).expect("enroll object");
    let worker_id = req_str(enroll_obj, "worker_id")
        .expect("worker_id")
        .to_owned();
    let spiffe_uri = req_str(enroll_obj, "spiffe_uri")
        .expect("spiffe_uri")
        .to_owned();
    let initial_cert_pem = req_str(enroll_obj, "svid_cert_pem")
        .expect("svid_cert_pem")
        .to_owned();
    let initial_key_pem = req_str(enroll_obj, "svid_key_pem")
        .expect("svid_key_pem")
        .to_owned();
    let trust_bundle_pem = req_str(enroll_obj, "trust_bundle_pem")
        .expect("trust_bundle_pem")
        .to_owned();

    assert!(worker_id.starts_with("worker-"));
    assert!(spiffe_uri.starts_with("spiffe://rvisor.test/region/us-west/worker/"));
    assert!(initial_cert_pem.contains("BEGIN CERTIFICATE"));
    assert!(initial_key_pem.contains("BEGIN PRIVATE KEY"));
    assert!(trust_bundle_pem.contains("BEGIN CERTIFICATE"));

    // 4. Replay of the single-use join token is rejected (401).
    let replay_resp = send_plain_http(enroll_addr, &enroll_req);
    assert_eq!(replay_resp.status, 401);

    // 5. Plain-HTTP POST /v1/renew without mTLS client SVID is rejected (401).
    let renew_req = HttpRequest::new("POST", "/v1/renew");
    assert_eq!(send_plain_http(enroll_addr, &renew_req).status, 401);

    // 6. Authenticated mTLS POST /v1/renew using the enrolled worker SVID succeeds (200)
    //    and returns a freshly minted certificate.
    let svid_dir = tmp.path().join("svid");
    fs::create_dir_all(&svid_dir).expect("create svid dir");
    let cert_path = svid_dir.join("worker.pem");
    let key_path = svid_dir.join("worker-key.pem");
    let bundle_path = svid_dir.join("trust-bundle.pem");
    fs::write(&cert_path, &initial_cert_pem).expect("write cert");
    fs::write(&key_path, &initial_key_pem).expect("write key");
    fs::write(&bundle_path, &trust_bundle_pem).expect("write bundle");

    let loaded = load_svid_from_pem_files(&SvidPemPaths::new(
        &cert_path,
        &key_path,
        &bundle_path,
        "rvisor.test",
    ))
    .expect("load enrolled worker SVID");

    let connector = ServiceMtlsConnector::new(ServiceMtlsClientConfig::new(
        "rvisor.test",
        None,
        vec![SvidRoleKind::Api],
        loaded.resolver,
        loaded.trust_bundle,
    ))
    .expect("build worker mTLS connector");

    let (mut mtls_stream, _peer) = connector
        .connect(enroll_mtls_addr)
        .expect("connect to enrollment mTLS listener");
    mtls_stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set mTLS read timeout");
    mtls_stream
        .get_ref()
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set mTLS write timeout");

    let renew_resp = send_http(&mut mtls_stream, &renew_req);
    assert_eq!(renew_resp.status, 200);
    let renew_json = parse_slice(&renew_resp.body, 64 * 1024).expect("parse renew response");
    let renew_obj = as_object(&renew_json).expect("renew object");
    assert_eq!(
        req_str(renew_obj, "worker_id").expect("worker_id"),
        worker_id
    );
    assert_eq!(
        req_str(renew_obj, "spiffe_uri").expect("spiffe_uri"),
        spiffe_uri
    );
    let renewed_cert_pem = req_str(renew_obj, "svid_cert_pem").expect("renewed cert");
    let renewed_key_pem = req_str(renew_obj, "svid_key_pem").expect("renewed key");
    assert!(renewed_cert_pem.contains("BEGIN CERTIFICATE"));
    assert!(renewed_key_pem.contains("BEGIN PRIVATE KEY"));
    assert_ne!(
        renewed_cert_pem, initial_cert_pem,
        "renewed certificate must have a fresh serial/key"
    );

    // 7. Clean shutdown stops enrollment listeners without hanging.
    server.shutdown();
}
