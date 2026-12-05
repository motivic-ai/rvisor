use super::ingress::{
    BEFORE_PATCH_UPSERT_HOOK, MAX_INGRESS_POOL_CAS_RETRIES, handle_ingress_upsert_route,
};
use crate::directory::{
    BalancingPolicy, ExposureMode, IngressLookupOutcome, IngressTarget, ReplicaAddress,
    ReplicaEndpoint, ReplicaState,
};
use crate::service_auth::ServiceAuthMode;
use crate::tenancy::AuthIdentity;
use rvisor_protocol::{JobId, ProjectId};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, JobCreateRequest,
    JobKind, JobRuntime, JobTier, LeaderTerm, PreemptionOutcome, RECORD_VERSION,
};

use super::*;
use crate::{ApiBackend, ApiConfig, ApiServer, IngressDirectory};

struct HookGuard;

impl HookGuard {
    fn set<F: FnMut(usize) + 'static>(f: F) -> Self {
        BEFORE_PATCH_UPSERT_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(f));
        });
        Self
    }
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        BEFORE_PATCH_UPSERT_HOOK.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

fn json_req(method: &str, path: &str, body: &str) -> HttpRequest {
    HttpRequest {
        method: method.to_owned(),
        path: path.to_owned(),
        query: None,
        headers: vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("Accept".to_owned(), "application/json".to_owned()),
        ],
        body: body.as_bytes().to_vec(),
        keep_alive: false,
    }
}

fn seed_job(log: &SharedShardLog, tenant_id: ProjectId, req_byte: u8) -> JobId {
    let req = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Warden,
        shape_class: 0,
        tenant_id,
        request_id: [req_byte; 16],
        manifest_digest: [0u8; 32],
        spec_digest: [req_byte; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms: u64::MAX,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    log.append_create(Some(LeaderTerm(1)), req, now_unix_ms())
        .unwrap()
        .job_id
}

#[test]
fn pool_retry_rechecks_inherited_replica_ownership() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let owned = seed_job(&log, 10, 1);
    let foreign = seed_job(&log, 20, 2);
    let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
    let srv = ApiServer::start(
        ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
            .with_ingress(dir.clone()),
    )
    .unwrap();
    let tenant = AuthIdentity::Tenant(10);
    let route = |body: &str| {
        handle_ingress_upsert_route(
            &json_req("POST", "/v1/ingress/routes", body),
            tenant,
            srv.test_state(),
            false,
        )
    };
    let seed = route(&format!(
        r#"{{"hostname":"pool.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"pool","replicas":[{{"job_id":"{owned}","port":80}}]}}}}"#
    ));
    assert_eq!(seed.status, 201);
    let mut admin_pool = dir.service_pool(10, "pool").0.unwrap();
    let IngressTarget::ReplicaPool { replicas, .. } = &mut admin_pool else {
        panic!("expected the seeded pool");
    };
    replicas.push(ReplicaEndpoint {
        job_id: foreign,
        address: ReplicaAddress::Port(80),
        state: ReplicaState::Ready,
        reported_load_score: 0,
    });
    let update = admin_pool.clone();
    let admin_dir = dir.clone();
    let _guard = HookGuard::set(move |attempt| {
        if attempt == 0 {
            admin_dir
                .upsert_route(
                    10,
                    true,
                    "pool.apps.rvisor.local",
                    ExposureMode::SharedProxy,
                    update.clone(),
                    None,
                )
                .unwrap();
        }
    });
    let resp = route(
        r#"{"hostname":"tenant.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"pool","drain_timeout_ms":321}}"#,
    );
    assert_eq!(
        resp.status, 404,
        "a pool retry must refuse an inherited foreign replica"
    );
    let body = String::from_utf8(resp.body).unwrap();
    assert!(body.contains("sandbox in inherited `replicas` not found"));
    assert!(
        !body.contains(&foreign.to_string()),
        "the retry must redact the inherited job ID"
    );
    assert!(matches!(
        dir.lookup("tenant.apps.rvisor.local"),
        IngressLookupOutcome::NotFound { .. }
    ));
    assert_eq!(dir.service_pool(10, "pool").0, Some(admin_pool));
}

#[test]
fn handle_ingress_upsert_route_retries_on_concurrent_pool_change_and_rechecks_b3() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let job1 = seed_job(&log, 10, 1);
    let job2 = seed_job(&log, 10, 2);
    let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
    let srv = ApiServer::start(
        ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
            .with_ingress(dir.clone()),
    )
    .expect("start api");
    let state = srv.test_state();

    // 1. First-write race: service does not exist when tenant reads; admin inserts it with
    //    an admin-managed `endpoint` replica before the write lock. Handler retries, re-runs
    //    B3, and refuses.
    {
        let dir_hook = dir.clone();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_hook = Arc::clone(&attempts);
        let _guard = HookGuard::set(move |attempt| {
            attempts_hook.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                dir_hook
                    .upsert_route(
                        10,
                        true,
                        "race-first-a.apps.rvisor.local",
                        ExposureMode::SharedProxy,
                        IngressTarget::ReplicaPool {
                            service_id: "svc-race-first".to_owned(),
                            tenant_id: 10,
                            balancing_policy: BalancingPolicy::RoundRobin,
                            scale_from_zero: false,
                            drain_timeout_ms: 10_000,
                            hold_timeout_ms: None,
                            max_held: None,
                            replicas: vec![ReplicaEndpoint {
                                job_id: job1,
                                address: ReplicaAddress::Endpoint("10.0.0.9:8080".to_owned()),
                                state: ReplicaState::Ready,
                                reported_load_score: 0,
                            }],
                            auth_mode: ServiceAuthMode::BearerToken,
                        },
                        None,
                    )
                    .unwrap();
            }
        });
        let req = json_req(
            "POST",
            "/v1/ingress/routes",
            r#"{"hostname":"race-first-b.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-race-first"}}"#,
        );
        let resp = handle_ingress_upsert_route(&req, AuthIdentity::Tenant(10), state, false);
        assert_eq!(
            resp.status,
            403,
            "body={}",
            String::from_utf8_lossy(&resp.body)
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(matches!(
            dir.lookup("race-first-b.apps.rvisor.local"),
            IngressLookupOutcome::NotFound { .. }
        ));
    }

    // 2. Concurrent valid update: between read and write, another valid update adds job2 and
    //    changes drain_timeout_ms. Handler retries once, re-validates both jobs, and commits.
    dir.upsert_route(
        10,
        false,
        "race-ok-a.apps.rvisor.local",
        ExposureMode::SharedProxy,
        IngressTarget::ReplicaPool {
            service_id: "svc-race-ok".to_owned(),
            tenant_id: 10,
            balancing_policy: BalancingPolicy::RoundRobin,
            scale_from_zero: false,
            drain_timeout_ms: 10_000,
            hold_timeout_ms: None,
            max_held: None,
            replicas: vec![ReplicaEndpoint {
                job_id: job1,
                address: ReplicaAddress::Port(19801),
                state: ReplicaState::Ready,
                reported_load_score: 0,
            }],
            auth_mode: ServiceAuthMode::BearerToken,
        },
        None,
    )
    .unwrap();
    {
        let dir_hook = dir.clone();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_hook = Arc::clone(&attempts);
        let _guard = HookGuard::set(move |attempt| {
            attempts_hook.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                dir_hook
                    .upsert_route(
                        10,
                        false,
                        "race-ok-a.apps.rvisor.local",
                        ExposureMode::SharedProxy,
                        IngressTarget::ReplicaPool {
                            service_id: "svc-race-ok".to_owned(),
                            tenant_id: 10,
                            balancing_policy: BalancingPolicy::LeastInFlight,
                            scale_from_zero: true,
                            drain_timeout_ms: 4321,
                            hold_timeout_ms: None,
                            max_held: None,
                            replicas: vec![
                                ReplicaEndpoint {
                                    job_id: job1,
                                    address: ReplicaAddress::Port(19801),
                                    state: ReplicaState::Ready,
                                    reported_load_score: 0,
                                },
                                ReplicaEndpoint {
                                    job_id: job2,
                                    address: ReplicaAddress::Port(19802),
                                    state: ReplicaState::Ready,
                                    reported_load_score: 0,
                                },
                            ],
                            auth_mode: ServiceAuthMode::Public,
                        },
                        None,
                    )
                    .unwrap();
            }
        });
        let req = json_req(
            "POST",
            "/v1/ingress/routes",
            r#"{"hostname":"race-ok-b.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-race-ok"}}"#,
        );
        let resp = handle_ingress_upsert_route(&req, AuthIdentity::Tenant(10), state, false);
        assert_eq!(
            resp.status,
            201,
            "body={}",
            String::from_utf8_lossy(&resp.body)
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        let IngressLookupOutcome::Resolved(rec_b) = dir.lookup("race-ok-b.apps.rvisor.local")
        else {
            panic!("expected race-ok-b to resolve");
        };
        if let IngressTarget::ReplicaPool {
            drain_timeout_ms,
            replicas,
            auth_mode,
            ..
        } = rec_b.target
        {
            assert_eq!(drain_timeout_ms, 4321);
            assert_eq!(replicas.len(), 2);
            assert_eq!(auth_mode, ServiceAuthMode::Public);
        } else {
            panic!("expected ReplicaPool");
        }
    }

    // 3. Exhausted retries: every attempt loses the race -> 503 with Retry-After, nothing written.
    {
        let dir_hook = dir.clone();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_hook = Arc::clone(&attempts);
        let _guard = HookGuard::set(move |attempt| {
            attempts_hook.fetch_add(1, Ordering::SeqCst);
            dir_hook
                .upsert_route(
                    10,
                    false,
                    "race-exhaust-a.apps.rvisor.local",
                    ExposureMode::SharedProxy,
                    IngressTarget::ReplicaPool {
                        service_id: "svc-race-exhaust".to_owned(),
                        tenant_id: 10,
                        balancing_policy: BalancingPolicy::RoundRobin,
                        scale_from_zero: false,
                        drain_timeout_ms: 10_000 + u32::try_from(attempt).unwrap(),
                        hold_timeout_ms: None,
                        max_held: None,
                        replicas: vec![],
                        auth_mode: ServiceAuthMode::BearerToken,
                    },
                    None,
                )
                .unwrap();
        });
        let req = json_req(
            "POST",
            "/v1/ingress/routes",
            r#"{"hostname":"race-exhaust-b.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-race-exhaust"}}"#,
        );
        let resp = handle_ingress_upsert_route(&req, AuthIdentity::Tenant(10), state, false);
        assert_eq!(
            resp.status,
            503,
            "body={}",
            String::from_utf8_lossy(&resp.body)
        );
        assert!(
            String::from_utf8_lossy(&resp.body).contains("ingress_pool_conflict"),
            "body={}",
            String::from_utf8_lossy(&resp.body)
        );
        assert!(
            resp.extra_headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("retry-after") && v == "1"),
            "expected Retry-After header: {:?}",
            resp.extra_headers
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            MAX_INGRESS_POOL_CAS_RETRIES + 1
        );
        assert!(matches!(
            dir.lookup("race-exhaust-b.apps.rvisor.local"),
            IngressLookupOutcome::NotFound { .. }
        ));
    }
}

#[test]
fn tenant_replica_pool_refuses_explicit_and_inherited_endpoints() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let owned = seed_job(&log, 10, 1);
    let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
    let srv = ApiServer::start(
        ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
            .with_ingress(dir.clone()),
    )
    .unwrap();
    let state = srv.test_state();

    // 1. Tenant specifying explicit `endpoint` is refused with 403 and nothing is written.
    let explicit = handle_ingress_upsert_route(
        &json_req(
            "POST",
            "/v1/ingress/routes",
            &format!(
                r#"{{"hostname":"explicit.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-ep","replicas":[{{"job_id":"{owned}","endpoint":"127.0.0.1:8080"}}]}}}}"#
            ),
        ),
        AuthIdentity::Tenant(10),
        state,
        false,
    );
    assert_eq!(explicit.status, 403);
    assert!(matches!(
        dir.lookup("explicit.apps.rvisor.local"),
        IngressLookupOutcome::NotFound { .. }
    ));

    // 2. Admin seeds the pool with an explicit `endpoint`; tenant cannot inherit it
    //    (including when inserted concurrently between read and CAS commit).
    let admin_seed = handle_ingress_upsert_route(
        &json_req(
            "POST",
            "/v1/ingress/routes",
            &format!(
                r#"{{"tenant_id":10,"hostname":"admin-ep.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-admin-ep","tenant_id":10,"replicas":[{{"job_id":"{owned}","endpoint":"127.0.0.1:9090"}}]}}}}"#
            ),
        ),
        AuthIdentity::Admin,
        state,
        false,
    );
    assert_eq!(admin_seed.status, 201);

    let inherit = handle_ingress_upsert_route(
        &json_req(
            "POST",
            "/v1/ingress/routes",
            r#"{"hostname":"inherit-ep.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-admin-ep"}}"#,
        ),
        AuthIdentity::Tenant(10),
        state,
        false,
    );
    assert_eq!(inherit.status, 403);
    assert!(matches!(
        dir.lookup("inherit-ep.apps.rvisor.local"),
        IngressLookupOutcome::NotFound { .. }
    ));

    // 3. Tenant replacing replicas with `port` entries succeeds.
    let replace_port = handle_ingress_upsert_route(
        &json_req(
            "POST",
            "/v1/ingress/routes",
            &format!(
                r#"{{"hostname":"port-ok.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-admin-ep","replicas":[{{"job_id":"{owned}","port":8080}}]}}}}"#
            ),
        ),
        AuthIdentity::Tenant(10),
        state,
        false,
    );
    assert_eq!(replace_port.status, 201);
    let IngressLookupOutcome::Resolved(rec) = dir.lookup("port-ok.apps.rvisor.local") else {
        panic!("expected port-ok to resolve");
    };
    let IngressTarget::ReplicaPool { replicas, .. } = rec.target else {
        panic!("expected replica_pool");
    };
    assert_eq!(replicas.len(), 1);
    assert_eq!(replicas[0].address, ReplicaAddress::Port(8080));
}

fn seed_vivid_job(log: &SharedShardLog, tenant_id: ProjectId, req_byte: u8) -> JobId {
    let req = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Vivid,
        shape_class: 0,
        tenant_id,
        request_id: [req_byte; 16],
        manifest_digest: [0u8; 32],
        spec_digest: [req_byte; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms: u64::MAX,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Terminate,
            false,
        ),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    log.append_create(Some(LeaderTerm(1)), req, 1)
        .expect("seed vivid job")
        .job_id
}

#[test]
fn admin_ingress_enforces_job_existence_and_rejects_vivid_targets() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let rvisor_job = seed_job(&log, 10, 1);
    let vivid_job = seed_vivid_job(&log, 10, 2);
    let missing_job = JobId::new(0, 999_999);
    let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
    let srv = ApiServer::start(
        ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
            .with_ingress(dir.clone()),
    )
    .expect("start api");
    let state = srv.test_state();

    // 1. Admin single_job with non-existent job_id -> 404 (both with and without explicit network_id).
    for body in [
        format!(
            r#"{{"tenant_id":10,"hostname":"miss1.apps.rvisor.local","job_id":"{missing_job}"}}"#
        ),
        format!(
            r#"{{"tenant_id":10,"hostname":"miss2.apps.rvisor.local","job_id":"{missing_job}","network_id":42}}"#
        ),
    ] {
        let resp = handle_ingress_upsert_route(
            &json_req("POST", "/v1/ingress/routes", &body),
            AuthIdentity::Admin,
            state,
            false,
        );
        assert_eq!(
            resp.status,
            404,
            "expected 404 for missing single_job, body={}",
            String::from_utf8_lossy(&resp.body)
        );
    }

    // 2. Admin single_job with Vivid job_id -> 400 invalid_request.
    let vivid_single = handle_ingress_upsert_route(
        &json_req(
            "POST",
            "/v1/ingress/routes",
            &format!(
                r#"{{"tenant_id":10,"hostname":"vivid1.apps.rvisor.local","job_id":"{vivid_job}","network_id":10}}"#
            ),
        ),
        AuthIdentity::Admin,
        state,
        false,
    );
    assert_eq!(vivid_single.status, 400);

    // 3. Admin single_job with existing rvisor job_id -> 201 Created.
    let ok_single = handle_ingress_upsert_route(
        &json_req(
            "POST",
            "/v1/ingress/routes",
            &format!(
                r#"{{"tenant_id":10,"hostname":"ok1.apps.rvisor.local","job_id":"{rvisor_job}","network_id":10}}"#
            ),
        ),
        AuthIdentity::Admin,
        state,
        false,
    );
    assert_eq!(ok_single.status, 201);

    // 4. Admin replica_pool with non-existent replica -> 404; Vivid replica -> 400; rvisor replica -> 201.
    let miss_pool = handle_ingress_upsert_route(
        &json_req(
            "POST",
            "/v1/ingress/routes",
            &format!(
                r#"{{"tenant_id":10,"hostname":"pool-miss.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-miss","replicas":[{{"job_id":"{missing_job}","endpoint":"127.0.0.1:9001"}}]}}}}"#
            ),
        ),
        AuthIdentity::Admin,
        state,
        false,
    );
    assert_eq!(miss_pool.status, 404);

    let vivid_pool = handle_ingress_upsert_route(
        &json_req(
            "POST",
            "/v1/ingress/routes",
            &format!(
                r#"{{"tenant_id":10,"hostname":"pool-vivid.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-vivid","replicas":[{{"job_id":"{vivid_job}","endpoint":"127.0.0.1:9002"}}]}}}}"#
            ),
        ),
        AuthIdentity::Admin,
        state,
        false,
    );
    assert_eq!(vivid_pool.status, 400);

    let ok_pool = handle_ingress_upsert_route(
        &json_req(
            "POST",
            "/v1/ingress/routes",
            &format!(
                r#"{{"tenant_id":10,"hostname":"pool-ok.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc-ok","replicas":[{{"job_id":"{rvisor_job}","endpoint":"127.0.0.1:9003"}}]}}}}"#
            ),
        ),
        AuthIdentity::Admin,
        state,
        false,
    );
    assert_eq!(ok_pool.status, 201);

    // 5. Admin replica_pool patch omitting `replicas` must ALSO validate inherited replicas.
    dir.upsert_route(
        10,
        true,
        "pool-stale.apps.rvisor.local",
        ExposureMode::SharedProxy,
        IngressTarget::ReplicaPool {
            service_id: "svc-stale".to_owned(),
            tenant_id: 10,
            balancing_policy: BalancingPolicy::RoundRobin,
            scale_from_zero: false,
            drain_timeout_ms: 5_000,
            hold_timeout_ms: None,
            max_held: None,
            replicas: vec![ReplicaEndpoint {
                job_id: missing_job,
                address: ReplicaAddress::Port(9004),
                state: ReplicaState::Ready,
                reported_load_score: 0,
            }],
            auth_mode: ServiceAuthMode::Public,
        },
        None,
    )
    .expect("seed stale replica in directory");

    let inherit_miss = handle_ingress_upsert_route(
        &json_req(
            "POST",
            "/v1/ingress/routes",
            r#"{"tenant_id":10,"hostname":"pool-stale-2.apps.rvisor.local","target":{"kind":"replica_pool","service_id":"svc-stale"}}"#,
        ),
        AuthIdentity::Admin,
        state,
        false,
    );
    assert_eq!(inherit_miss.status, 404);
}

#[test]
fn spawn_failed_response_distinguishes_gpu_hardware_mismatch() {
    let job_id = JobId::new(0, 42);
    let mismatch = snapshot::spawn_failed_response(
        true,
        job_id,
        -17,
        "gpu_hardware_mismatch: driver 550 != 580",
    );
    assert_eq!(mismatch.status, 409);
    let mismatch_body = String::from_utf8(mismatch.body).unwrap();
    assert!(mismatch_body.contains(r#""error":"gpu_hardware_mismatch""#));
    assert!(mismatch_body.contains(r#""code":-17"#));

    let generic = snapshot::spawn_failed_response(true, job_id, -14, "runtime init failed");
    assert_eq!(generic.status, 502);
    let generic_body = String::from_utf8(generic.body).unwrap();
    assert!(generic_body.contains(r#""error":"spawn_failed""#));
    assert!(generic_body.contains(r#""code":-14"#));
}
