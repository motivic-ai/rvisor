use std::io::BufReader;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvisor_common::http1::{HttpLimits, HttpRequest, HttpResponse, read_response, write_request};
use rvisor_protocol::JobId;

use crate::blackout::{DEFAULT_DATA_PREFIX_48, derive_sandbox_ipv6};
use crate::proxy_tier::{BalancingPolicy, ServicePool};

use super::push_activate::{
    INGRESS_ACTIVATE_PATH, INGRESS_ROLLBACK_PATH, MemberPushReceiver, MemberPushReceiverConfig,
};
use super::*;

const TEST_EPOCH_HEX: &str = "0123456789abcdef";
const TEST_TOKEN: &str = "rvrt_push_secret_token_12345";

fn dummy_directory_with_pool(
    service_id: &str,
    tenant_id: u64,
    auto_resume_job: Option<JobId>,
) -> (Arc<ApiIngressDirectory>, Arc<ServicePool>) {
    let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
        ApiClientConfig::new("127.0.0.1:9".parse().unwrap()),
    )));
    let pool = Arc::new(ServicePool::new(
        service_id.to_owned(),
        tenant_id,
        BalancingPolicy::RoundRobin,
        true,
    ));
    dir.adopt_service_pool(Arc::clone(&pool)).unwrap();
    if let Some(job_id) = auto_resume_job {
        dir.register_auto_resume_target(service_id, AutoResumeTarget { job_id, tenant_id });
    }
    (dir, pool)
}

fn send_raw_request(
    addr: SocketAddr,
    method: &str,
    target: &str,
    bearer: Option<&str>,
    body: Option<&str>,
) -> HttpResponse {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();

    let mut req = HttpRequest::new(method, target);
    req.headers
        .push(("Host".to_owned(), "127.0.0.1".to_owned()));
    if let Some(tok) = bearer {
        req.headers
            .push(("Authorization".to_owned(), format!("Bearer {tok}")));
    }
    if let Some(b) = body {
        req.headers
            .push(("Content-Type".to_owned(), "application/json".to_owned()));
        req.body = b.as_bytes().to_vec();
    }
    write_request(&mut stream, &req).unwrap();
    let mut reader = BufReader::new(&mut stream);
    read_response(&mut reader, &HttpLimits::default()).unwrap()
}

#[test]
fn push_receiver_fails_closed_without_auth_and_redacts_debug() {
    let (dir, _) = dummy_directory_with_pool("svc-a", 42, None);
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

    // Neither bearer_token nor svid_mtls -> InvalidInput.
    let err = MemberPushReceiver::start(MemberPushReceiverConfig::new(addr), Arc::clone(&dir))
        .err()
        .expect("unauthenticated push receiver must fail closed");
    assert!(matches!(err, ApiClientError::InvalidInput(_)));

    // Empty/whitespace bearer_token -> InvalidInput.
    let err_empty = MemberPushReceiver::start(
        MemberPushReceiverConfig::new(addr).with_bearer_token("   "),
        dir,
    )
    .err()
    .expect("whitespace bearer_token must fail closed");
    assert!(matches!(err_empty, ApiClientError::InvalidInput(_)));

    // Debug output redacts bearer_token.
    let cfg = MemberPushReceiverConfig::new(addr).with_bearer_token(TEST_TOKEN);
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains(TEST_TOKEN), "secret leaked in Debug: {dbg}");
    assert!(dbg.contains("[REDACTED]"));
}

#[test]
fn push_receiver_enforces_auth_routes_and_activates_endpoint_or_port() {
    let job_id = JobId::new(1, 501);
    let (dir, pool) = dummy_directory_with_pool("tunnel-push", 42, Some(job_id));

    let activated_services = Arc::new(Mutex::new(Vec::<String>::new()));
    let act_clone = Arc::clone(&activated_services);
    dir.register_activation_listener(Arc::new(move |svc| {
        act_clone.lock().unwrap().push(svc.to_owned());
    }));

    let mut receiver = MemberPushReceiver::start(
        MemberPushReceiverConfig::new("127.0.0.1:0".parse().unwrap()).with_bearer_token(TEST_TOKEN),
        Arc::clone(&dir),
    )
    .expect("start push receiver");
    let addr = receiver.local_addr();

    // GET /healthz -> 200 OK without auth.
    let health = send_raw_request(addr, "GET", "/healthz", None, None);
    assert_eq!(health.status, 200);
    assert_eq!(health.body, br#"{"ok":true}"#);

    // Wrong method & unknown route.
    assert_eq!(
        send_raw_request(addr, "POST", "/healthz", None, None).status,
        405
    );
    assert_eq!(
        send_raw_request(addr, "GET", INGRESS_ACTIVATE_PATH, Some(TEST_TOKEN), None).status,
        405
    );
    assert_eq!(
        send_raw_request(addr, "GET", "/does-not-exist", Some(TEST_TOKEN), None).status,
        404
    );

    // Missing or wrong bearer token -> 401 without mutating pool.
    let valid_body = format!(
        r#"{{"service_id":"tunnel-push","job_id":"{job_id}","endpoint":"127.0.0.1:8080","tenant_id":42,"directory_epoch":"{TEST_EPOCH_HEX}","directory_version":5}}"#
    );
    assert_eq!(
        send_raw_request(addr, "POST", INGRESS_ACTIVATE_PATH, None, Some(&valid_body)).status,
        401
    );
    assert_eq!(
        send_raw_request(
            addr,
            "POST",
            INGRESS_ACTIVATE_PATH,
            Some("rvrt_wrong_token"),
            Some(&valid_body),
        )
        .status,
        401
    );
    assert_eq!(pool.eligible_replica_count(), 0);
    assert!(activated_services.lock().unwrap().is_empty());

    // Malformed / missing endpoint -> 400.
    for bad in [
        r#"not json"#,
        r#"{"service_id":"tunnel-push","job_id":"1:501"}"#,
        r#"{"service_id":"tunnel-push","job_id":"1:501","endpoint":"127.0.0.1:8080","port":8080}"#,
        r#"{"service_id":"tunnel-push","job_id":"1:501","port":0}"#,
    ] {
        assert_eq!(
            send_raw_request(
                addr,
                "POST",
                INGRESS_ACTIVATE_PATH,
                Some(TEST_TOKEN),
                Some(bad),
            )
            .status,
            400,
            "expected 400 for body: {bad}"
        );
    }

    // Valid push with endpoint -> 200 activated:true, pool updated, listener invoked.
    let resp = send_raw_request(
        addr,
        "POST",
        INGRESS_ACTIVATE_PATH,
        Some(TEST_TOKEN),
        Some(&valid_body),
    );
    assert_eq!(resp.status, 200);
    let body_str = std::str::from_utf8(&resp.body).unwrap();
    assert!(body_str.contains(r#""activated":true"#), "body={body_str}");
    assert_eq!(pool.eligible_replica_count(), 1);
    assert_eq!(
        pool.eligible_replicas(),
        vec![(job_id, "127.0.0.1:8080".parse().unwrap())]
    );
    assert_eq!(
        activated_services.lock().unwrap().as_slice(),
        &["tunnel-push"]
    );

    // Valid push with port (higher version) derives IPv6 from (data_prefix_48, job_id).
    let port_body = format!(
        r#"{{"service_id":"tunnel-push","job_id":"{job_id}","port":9090,"tenant_id":42,"directory_epoch":"{TEST_EPOCH_HEX}","directory_version":6}}"#
    );
    let port_resp = send_raw_request(
        addr,
        "POST",
        INGRESS_ACTIVATE_PATH,
        Some(TEST_TOKEN),
        Some(&port_body),
    );
    assert_eq!(port_resp.status, 200);
    let expected_v6 = SocketAddr::from((derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_id), 9090));
    assert_eq!(pool.eligible_replicas(), vec![(job_id, expected_v6)]);

    receiver.shutdown();
}

#[test]
fn push_receiver_enforces_fail_closed_tenant_job_unknown_service_and_stale_version() {
    let job_id = JobId::new(1, 601);
    let wrong_job_id = JobId::new(1, 999);
    let (dir, pool) = dummy_directory_with_pool("tunnel-guard", 42, Some(job_id));

    let listener_hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&listener_hits);
    dir.register_activation_listener(Arc::new(move |_| {
        hits_bg.fetch_add(1, Ordering::AcqRel);
    }));

    let mut receiver = MemberPushReceiver::start(
        MemberPushReceiverConfig::new("127.0.0.1:0".parse().unwrap()).with_bearer_token(TEST_TOKEN),
        Arc::clone(&dir),
    )
    .expect("start push receiver");
    let addr = receiver.local_addr();

    // Unknown service -> 404.
    let unknown_svc = format!(
        r#"{{"service_id":"no-such-svc","job_id":"{job_id}","endpoint":"127.0.0.1:8080"}}"#
    );
    assert_eq!(
        send_raw_request(
            addr,
            "POST",
            INGRESS_ACTIVATE_PATH,
            Some(TEST_TOKEN),
            Some(&unknown_svc),
        )
        .status,
        404
    );

    // Tenant mismatch -> 403.
    let wrong_tenant = format!(
        r#"{{"service_id":"tunnel-guard","job_id":"{job_id}","endpoint":"127.0.0.1:8080","tenant_id":99}}"#
    );
    assert_eq!(
        send_raw_request(
            addr,
            "POST",
            INGRESS_ACTIVATE_PATH,
            Some(TEST_TOKEN),
            Some(&wrong_tenant),
        )
        .status,
        403
    );

    // Job mismatch against auto_resume_target -> 403.
    let wrong_job = format!(
        r#"{{"service_id":"tunnel-guard","job_id":"{wrong_job_id}","endpoint":"127.0.0.1:8080","tenant_id":42}}"#
    );
    assert_eq!(
        send_raw_request(
            addr,
            "POST",
            INGRESS_ACTIVATE_PATH,
            Some(TEST_TOKEN),
            Some(&wrong_job),
        )
        .status,
        403
    );
    assert_eq!(pool.eligible_replica_count(), 0);
    assert_eq!(listener_hits.load(Ordering::Acquire), 0);

    // Activate at directory_version=10.
    let v10 = format!(
        r#"{{"service_id":"tunnel-guard","job_id":"{job_id}","endpoint":"127.0.0.1:8010","tenant_id":42,"directory_epoch":"{TEST_EPOCH_HEX}","directory_version":10}}"#
    );
    let r10 = send_raw_request(
        addr,
        "POST",
        INGRESS_ACTIVATE_PATH,
        Some(TEST_TOKEN),
        Some(&v10),
    );
    assert_eq!(r10.status, 200);
    assert_eq!(listener_hits.load(Ordering::Acquire), 1);

    // Stale push at directory_version=9 -> 200 activated:false, pool unchanged, listener not fired.
    let v9 = format!(
        r#"{{"service_id":"tunnel-guard","job_id":"{job_id}","endpoint":"127.0.0.1:8009","tenant_id":42,"directory_epoch":"{TEST_EPOCH_HEX}","directory_version":9}}"#
    );
    let r9 = send_raw_request(
        addr,
        "POST",
        INGRESS_ACTIVATE_PATH,
        Some(TEST_TOKEN),
        Some(&v9),
    );
    assert_eq!(r9.status, 200);
    let body9 = std::str::from_utf8(&r9.body).unwrap();
    assert!(body9.contains(r#""activated":false"#), "body={body9}");
    assert_eq!(listener_hits.load(Ordering::Acquire), 1);
    assert_eq!(
        pool.eligible_replicas(),
        vec![(job_id, "127.0.0.1:8010".parse().unwrap())]
    );

    receiver.shutdown();
}

#[test]
fn push_receiver_handles_rollback_with_fail_closed_auth_and_preserves_pool() {
    let job_id = JobId::new(1, 701);
    let wrong_job_id = JobId::new(1, 702);
    let (dir, pool) = dummy_directory_with_pool("tunnel-rollback", 42, Some(job_id));
    let endpoint: SocketAddr = "127.0.0.1:8085".parse().unwrap();
    pool.add_replica(job_id, endpoint);

    let mut receiver = MemberPushReceiver::start(
        MemberPushReceiverConfig::new("127.0.0.1:0".parse().unwrap()).with_bearer_token(TEST_TOKEN),
        Arc::clone(&dir),
    )
    .expect("start push receiver");
    let addr = receiver.local_addr();

    // Wrong HTTP method -> 405.
    assert_eq!(
        send_raw_request(addr, "GET", INGRESS_ROLLBACK_PATH, Some(TEST_TOKEN), None).status,
        405
    );

    let valid_body =
        format!(r#"{{"service_id":"tunnel-rollback","job_id":"{job_id}","tenant_id":42}}"#);

    // Missing or wrong bearer -> 401.
    assert_eq!(
        send_raw_request(addr, "POST", INGRESS_ROLLBACK_PATH, None, Some(&valid_body)).status,
        401
    );
    assert_eq!(
        send_raw_request(
            addr,
            "POST",
            INGRESS_ROLLBACK_PATH,
            Some("rvrt_bad_token"),
            Some(&valid_body),
        )
        .status,
        401
    );

    // Malformed body -> 400.
    assert_eq!(
        send_raw_request(
            addr,
            "POST",
            INGRESS_ROLLBACK_PATH,
            Some(TEST_TOKEN),
            Some(r#"{"service_id":"","job_id":"1:701"}"#),
        )
        .status,
        400
    );

    // Tenant mismatch -> 403.
    let wrong_tenant =
        format!(r#"{{"service_id":"tunnel-rollback","job_id":"{job_id}","tenant_id":99}}"#);
    assert_eq!(
        send_raw_request(
            addr,
            "POST",
            INGRESS_ROLLBACK_PATH,
            Some(TEST_TOKEN),
            Some(&wrong_tenant),
        )
        .status,
        403
    );

    // Job mismatch against auto_resume_target -> 403.
    let wrong_job =
        format!(r#"{{"service_id":"tunnel-rollback","job_id":"{wrong_job_id}","tenant_id":42}}"#);
    assert_eq!(
        send_raw_request(
            addr,
            "POST",
            INGRESS_ROLLBACK_PATH,
            Some(TEST_TOKEN),
            Some(&wrong_job),
        )
        .status,
        403
    );

    // Unknown service -> 404.
    let unknown_svc = format!(r#"{{"service_id":"no-such-svc","job_id":"{job_id}"}}"#);
    assert_eq!(
        send_raw_request(
            addr,
            "POST",
            INGRESS_ROLLBACK_PATH,
            Some(TEST_TOKEN),
            Some(&unknown_svc),
        )
        .status,
        404
    );

    // Pool without matching member -> 404.
    let empty_pool = Arc::new(ServicePool::new(
        "tunnel-empty".to_owned(),
        42,
        BalancingPolicy::RoundRobin,
        true,
    ));
    dir.adopt_service_pool(empty_pool).unwrap();
    let missing_member =
        format!(r#"{{"service_id":"tunnel-empty","job_id":"{job_id}","tenant_id":42}}"#);
    assert_eq!(
        send_raw_request(
            addr,
            "POST",
            INGRESS_ROLLBACK_PATH,
            Some(TEST_TOKEN),
            Some(&missing_member),
        )
        .status,
        404
    );

    // None of the rejected pushes bumped reset_gen.
    assert_eq!(
        pool.replica_reset_generations(),
        vec![(job_id, endpoint, 0)]
    );

    // Valid rollback push -> 200 reset:true, reset_gen:1, eligible_replica_count() == 1.
    let resp = send_raw_request(
        addr,
        "POST",
        INGRESS_ROLLBACK_PATH,
        Some(TEST_TOKEN),
        Some(&valid_body),
    );
    assert_eq!(resp.status, 200);
    let body = std::str::from_utf8(&resp.body).unwrap();
    assert!(body.contains(r#""reset":true"#), "body={body}");
    assert!(body.contains(r#""reset_gen":1"#), "body={body}");
    assert_eq!(pool.eligible_replica_count(), 1);
    assert_eq!(
        pool.replica_reset_generations(),
        vec![(job_id, endpoint, 1)]
    );
    assert_eq!(
        dir.auto_resume_target("tunnel-rollback"),
        Some(AutoResumeTarget {
            job_id,
            tenant_id: 42,
        })
    );

    receiver.shutdown();
}
