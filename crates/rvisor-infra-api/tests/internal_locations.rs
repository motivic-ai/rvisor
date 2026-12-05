//! `GET /internal/v1/locations/<job_id>` on the internal listener, against an API over an embedded shard log.

#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, BalancingPolicy, DEFAULT_APPS_DOMAIN, ExposureMode,
    IngressTarget, MultiShardConfig, ReplicaAddress, ReplicaEndpoint, ReplicaState,
    ServiceAuthMode, ShardEndpoint, TenantQuotaMode, TenantRecord, TenantRegistry,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{LogServer, ShardLog, SharedShardLog};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, ExitReason, ExitRecord,
    HashAlgorithm, HostArch, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, LeaderTerm,
    LeaseTerm, MESH_ID_BIT, PlacementEpoch, PlacementRecord, PreemptionOutcome, RECORD_VERSION,
    ShardId, WorkerId, pack_shard_id,
};

const ADMIN: &str = "admin-locations";
const SIGNER: &str = "signer-locations";
const REGION: u8 = 3;
const TERM: LeaderTerm = LeaderTerm(1);

struct Fixture {
    log: SharedShardLog,
    api: ApiServer,
    tenant_key: String,
    next_request: u8,
}

impl Fixture {
    fn new() -> Self {
        let shard: ShardId = pack_shard_id(REGION, 0).unwrap();
        let log = SharedShardLog::new(ShardLog::in_memory(shard, TERM));
        Self::over(log.clone(), ApiBackend::EmbeddedLog(log))
    }

    fn over(log: SharedShardLog, backend: ApiBackend) -> Self {
        let tenants = TenantRegistry::new();
        tenants
            .create_tenant(TenantRecord::new(100, "tenant", TenantQuotaMode::HomeShard))
            .unwrap();
        let tenant_key = tenants.issue_api_key(100, "key").unwrap().plaintext_key;
        let api = ApiServer::start(
            ApiConfig::new("127.0.0.1:0".parse().unwrap(), backend)
                .with_api_key(Some(ADMIN.into()))
                .with_ingress_signer_token(Some(SIGNER.into()))
                .with_tenants(tenants),
        )
        .unwrap();
        Self {
            log,
            api,
            tenant_key,
            next_request: 1,
        }
    }

    fn job(&mut self, environment_id: u32, mesh_ids: [u64; 4]) -> JobId {
        let request = self.next_request;
        self.next_request += 1;
        create(&self.log, request, environment_id, mesh_ids)
    }

    fn worker(&self, worker_id: WorkerId, tunnel_addr: &str) {
        register(&self.log, worker_id, "", tunnel_addr);
    }

    fn place(&self, job: JobId, worker_id: WorkerId, epoch: u64, network_id: u64) {
        place(&self.log, job, worker_id, epoch, network_id);
    }

    fn request(&self, method: &str, path: &str, key: Option<&str>) -> (u16, String) {
        http(self.api.internal_addr(), method, path, key)
    }

    fn location(&self, job: JobId) -> (u16, String) {
        self.request("GET", &format!("/internal/v1/locations/{job}"), Some(ADMIN))
    }
}

fn create(log: &SharedShardLog, request: u8, environment_id: u32, mesh_ids: [u64; 4]) -> JobId {
    create_for(log, 100, request, environment_id, mesh_ids)
}

fn create_for(
    log: &SharedShardLog,
    tenant_id: u64,
    request: u8,
    environment_id: u32,
    mesh_ids: [u64; 4],
) -> JobId {
    let create = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Warden,
        shape_class: 0,
        tenant_id,
        request_id: [request; 16],
        manifest_digest: [0; 32],
        spec_digest: [request; 32],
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
        environment_id,
        mesh_ids,
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    log.append_create(Some(TERM), create, 1_700_000_000_000)
        .unwrap()
        .job_id
}

fn register(log: &SharedShardLog, worker_id: WorkerId, listen_addr: &str, tunnel_addr: &str) {
    let identity = format!("worker-{worker_id}");
    register_as(log, worker_id, identity, listen_addr, tunnel_addr);
}

fn register_as(
    log: &SharedShardLog,
    worker_id: WorkerId,
    identity: String,
    listen_addr: &str,
    tunnel_addr: &str,
) {
    log.register_worker(WorkerSummary {
        worker_id,
        identity,
        spiffe_uri: String::new(),
        listen_addr: listen_addr.into(),
        tunnel_addr: tunnel_addr.into(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(1),
        total_cpu_millis: 16_000,
        free_cpu_millis: 16_000,
        total_memory_mib: 32_768,
        free_memory_mib: 32_768,
        reclaimable: false,
        draining: false,
        active_jobs: 0,
    });
}

fn place(log: &SharedShardLog, job: JobId, worker_id: WorkerId, epoch: u64, network_id: u64) {
    log.append_placement(
        TERM,
        PlacementRecord::assigned(
            job,
            worker_id,
            Attempt(1),
            PlacementEpoch(epoch),
            network_id,
            0,
            1_000,
        ),
    )
    .unwrap();
}

fn admin_api(backend: ApiBackend) -> ApiServer {
    ApiServer::start(
        ApiConfig::new("127.0.0.1:0".parse().unwrap(), backend).with_api_key(Some(ADMIN.into())),
    )
    .unwrap()
}

fn locate(api: &ApiServer, job: JobId) -> (u16, String) {
    http(
        api.internal_addr(),
        "GET",
        &format!("/internal/v1/locations/{job}"),
        Some(ADMIN),
    )
}

fn http(addr: SocketAddr, method: &str, path: &str, key: Option<&str>) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let auth = key.map_or(String::new(), |k| format!("Authorization: Bearer {k}\r\n"));
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Connection: close\r\n\r\n"
    )
    .unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let status = raw.split(' ').nth(1).unwrap().parse().unwrap();
    let body = raw.split_once("\r\n\r\n").map_or("", |(_, b)| b).to_owned();
    (status, body)
}

fn home(job: JobId) -> u64 {
    job.private_network_id().unwrap()
}

#[test]
fn a_placed_job_answers_its_worker_tunnel_epoch_and_networks() {
    let mut f = Fixture::new();
    let (mesh_a, mesh_b) = (MESH_ID_BIT | 11, MESH_ID_BIT | 12);
    let job = f.job(7, [mesh_a, mesh_b, 0, 0]);
    f.worker(1, "10.0.0.1:7000");
    f.worker(77, "10.0.0.7:7000");
    f.worker(99, "10.0.0.99:7000");
    f.place(job, 77, 42, home(job));

    let (status, body) = f.location(job);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        format!(
            "{{\"environment_id\":7,\"epoch\":42,\"job_id\":\"{job}\",\"mesh_ids\":[{mesh_a},{mesh_b}],\"network_id\":{},\"region_id\":{REGION},\"tenant_id\":100,\"tunnel_addr\":\"10.0.0.7:7000\",\"worker_id\":77}}\n",
            home(job),
        )
    );
    assert_ne!(home(job), 100, "the home network is not the tenant's id");
}

#[test]
fn a_worker_without_a_tunnel_address_is_answered_without_one() {
    let mut f = Fixture::new();
    let job = f.job(0, [0; 4]);
    f.worker(78, "");
    f.place(job, 78, 1, home(job));

    let (status, body) = f.location(job);
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("tunnel_addr"), "{body}");
    assert!(body.contains(r#""mesh_ids":[]"#), "{body}");
}

#[test]
fn a_job_that_is_not_placed_is_not_found() {
    let mut f = Fixture::new();
    f.worker(77, "10.0.0.7:7000");

    let pending = f.job(0, [0; 4]);
    let exited = f.job(0, [0; 4]);
    f.place(exited, 77, 1, home(exited));
    f.log
        .append_exit(
            TERM,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: exited,
                reason: ExitReason::Exited,
                worker_id: 77,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1_700_000_000_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();
    let unknown = JobId::new(pending.shard, 9_999);

    for job in [pending, exited, unknown] {
        let (status, body) = f.location(job);
        assert_eq!(status, 404, "{job}: {body}");
        assert!(body.contains(r#""error":"not_placed""#), "{job}: {body}");
    }
}

#[test]
fn a_placement_without_the_jobs_home_network_is_refused() {
    let mut f = Fixture::new();
    f.worker(77, "10.0.0.7:7000");
    for network_id in [0, 100] {
        let job = f.job(0, [0; 4]);
        f.place(job, 77, 1, network_id);
        let (status, body) = f.location(job);
        assert_eq!(status, 409, "{network_id}: {body}");
        assert!(
            body.contains(r#""error":"incompatible_placement""#),
            "{network_id}: {body}"
        );
    }
}

#[test]
fn a_placement_on_a_worker_nobody_registered_is_unavailable() {
    let mut f = Fixture::new();
    let job = f.job(0, [0; 4]);
    f.place(job, 79, 1, home(job));
    let (status, body) = f.location(job);
    assert_eq!(status, 503, "{body}");
    assert!(body.contains(r#""error":"worker_not_found""#), "{body}");
}

#[test]
fn the_admin_key_and_the_ingress_signer_token_read_a_location() {
    let mut f = Fixture::new();
    let job = f.job(0, [0; 4]);
    f.worker(77, "10.0.0.7:7000");
    f.place(job, 77, 1, home(job));
    let path = format!("/internal/v1/locations/{job}");

    assert_eq!(f.request("GET", &path, None).0, 401);
    assert_eq!(f.request("GET", &path, Some(&f.tenant_key)).0, 403);
    assert_eq!(f.request("GET", &path, Some("not-a-key")).0, 401);
    let admin = f.request("GET", &path, Some(ADMIN));
    assert_eq!(admin.0, 200);
    assert_eq!(f.request("GET", &path, Some(SIGNER)), admin);
    assert_eq!(f.request("POST", &path, Some(ADMIN)).0, 405);
    assert_eq!(f.request("POST", &path, Some(SIGNER)).0, 405);
    assert_eq!(
        f.request("GET", "/internal/v1/locations/not-a-job", Some(ADMIN))
            .0,
        400
    );
    // Removed public-listener internal routes must return 404.
    assert_eq!(
        http(
            f.api.local_addr(),
            "GET",
            &format!("/v1/internal/locations/{job}"),
            Some(ADMIN),
        )
        .0,
        404
    );
    assert_eq!(http(f.api.local_addr(), "GET", &path, Some(ADMIN)).0, 404);
}

#[test]
fn a_signer_token_alone_reads_a_location() {
    let shard = pack_shard_id(REGION, 0).unwrap();
    let log = SharedShardLog::new(ShardLog::in_memory(shard, TERM));
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_ingress_signer_token(Some(SIGNER.into())),
    )
    .unwrap();
    let job = create(&log, 1, 0, [0; 4]);
    register(&log, 77, "", "10.0.0.7:7000");
    place(&log, job, 77, 1, home(job));
    let path = format!("/internal/v1/locations/{job}");

    assert_eq!(http(api.internal_addr(), "GET", &path, Some(SIGNER)).0, 200);
    assert_eq!(http(api.internal_addr(), "GET", &path, Some(ADMIN)).0, 401);
    assert_eq!(http(api.internal_addr(), "GET", &path, None).0, 401);
}

fn pool(service_id: &str, jobs: &[JobId]) -> IngressTarget {
    pool_of(100, service_id, jobs)
}

fn pool_of(tenant_id: u64, service_id: &str, jobs: &[JobId]) -> IngressTarget {
    IngressTarget::ReplicaPool {
        service_id: service_id.into(),
        tenant_id,
        balancing_policy: BalancingPolicy::RoundRobin,
        scale_from_zero: false,
        drain_timeout_ms: 1_000,
        hold_timeout_ms: None,
        max_held: None,
        replicas: jobs
            .iter()
            .map(|&job_id| ReplicaEndpoint {
                job_id,
                address: ReplicaAddress::Endpoint("10.0.0.7:8080".into()),
                state: ReplicaState::Ready,
                reported_load_score: 0,
            })
            .collect(),
        auth_mode: ServiceAuthMode::BearerToken,
    }
}

#[test]
fn a_scoped_router_token_reads_only_its_own_tenants_jobs_in_its_own_pool() {
    let mut f = Fixture::new();
    let member = f.job(0, [0; 4]);
    let other_service = f.job(0, [0; 4]);
    let unlisted = f.job(0, [0; 4]);
    let foreign = create_for(&f.log, 200, 99, 0, [0; 4]);
    let listed_absent = JobId::new(member.shard, 1 << 40);
    let absent = JobId::new(member.shard, (1 << 40) + 1);
    f.worker(77, "10.0.0.7:7000");
    for job in [member, other_service, unlisted, foreign] {
        f.place(job, 77, 1, home(job));
    }
    // Nothing ties a listed replica to the pool's tenant or to a job that exists.
    for (label, service_id, jobs) in [
        ("web-a", "svc-a", vec![member, foreign, listed_absent]),
        ("web-b", "svc-b", vec![other_service]),
    ] {
        f.api
            .ingress()
            .upsert_route(
                100,
                true,
                &format!("{label}.{DEFAULT_APPS_DOMAIN}"),
                ExposureMode::SharedProxy,
                pool(service_id, &jobs),
                None,
            )
            .unwrap();
    }
    let issued = f
        .api
        .router_tokens()
        .issue(100, "svc-a", "router", 1)
        .unwrap();
    let get = |job: String| {
        f.request(
            "GET",
            &format!("/internal/v1/locations/{job}"),
            Some(&issued.token),
        )
    };

    let by_admin = f.location(member);
    assert_eq!(by_admin.0, 200, "{}", by_admin.1);
    assert_eq!(get(member.to_string()), by_admin);
    let member_path = format!("/internal/v1/locations/{member}");
    assert_eq!(
        f.request("HEAD", &member_path, Some(&issued.token)),
        (200, String::new())
    );
    assert_eq!(f.location(foreign).0, 200);
    // A path beside the route is not the route, for either credential.
    for path in [
        format!("/internal/v1/locations-extra/{member}"),
        format!("/internal/v1/locations{member}"),
    ] {
        for token in [SIGNER, issued.token.as_str()] {
            assert_ne!(f.request("GET", &path, Some(token)).0, 200, "{path}");
        }
    }

    let refused = get(other_service.to_string());
    assert_eq!(refused.0, 403, "{}", refused.1);
    for job in [
        unlisted.to_string(),
        foreign.to_string(),
        listed_absent.to_string(),
        absent.to_string(),
        "not-a-job".to_owned(),
    ] {
        assert_eq!(get(job.clone()), refused, "{job}");
    }
    for job in [member, foreign, listed_absent, other_service] {
        let path = format!("/internal/v1/locations/{job}");
        assert_eq!(
            f.request("POST", &path, Some(&issued.token)),
            refused,
            "{job}"
        );
    }

    // A pool on another tenant's route, and one on a host that is not routable (a custom
    // domain nobody verified), give their service's token nothing, though each lists a job of
    // the token's tenant.
    for (tenant_id, host, service_id) in [
        (200, format!("web-c.{DEFAULT_APPS_DOMAIN}"), "svc-c"),
        (100, "locations.example.com".to_owned(), "svc-d"),
    ] {
        f.api
            .ingress()
            .upsert_route(
                tenant_id,
                true,
                &host,
                ExposureMode::SharedProxy,
                pool_of(tenant_id, service_id, &[unlisted]),
                None,
            )
            .unwrap();
        let token = f
            .api
            .router_tokens()
            .issue(100, service_id, "router", 1)
            .unwrap()
            .token;
        let path = format!("/internal/v1/locations/{unlisted}");
        assert_eq!(
            f.request("GET", &path, Some(&token)),
            refused,
            "{service_id}"
        );
    }

    assert!(
        f.api
            .router_tokens()
            .revoke("svc-a", &issued.metadata.token_id)
    );
    assert_eq!(get(member.to_string()).0, 401);
}

#[test]
fn a_scoped_router_token_is_refused_a_foreign_job_before_its_shards_workers_are_read() {
    let shard = pack_shard_id(REGION, 0).unwrap();
    let log = SharedShardLog::new(ShardLog::in_memory(shard, TERM));
    let server = LogServer::bind("127.0.0.1:0", log.clone()).unwrap();
    let f = Fixture::over(log, ApiBackend::RemoteLog(server.local_addr()));
    let foreign = create_for(&f.log, 200, 99, 0, [0; 4]);
    let absent = JobId::new(foreign.shard, 1 << 40);
    f.worker(77, "10.0.0.7:7000");
    f.place(foreign, 77, 1, home(foreign));
    f.api
        .ingress()
        .upsert_route(
            100,
            true,
            &format!("web-a.{DEFAULT_APPS_DOMAIN}"),
            ExposureMode::SharedProxy,
            pool("svc-a", &[foreign, absent]),
            None,
        )
        .unwrap();
    let issued = f
        .api
        .router_tokens()
        .issue(100, "svc-a", "router", 1)
        .unwrap();
    let get = |job: JobId| {
        f.request(
            "GET",
            &format!("/internal/v1/locations/{job}"),
            Some(&issued.token),
        )
    };

    // Register far more worker bytes than a single ListWorkers frame can hold. The locations route
    // reads only the job's own worker via QueryJobLocation (#2247), so admin succeeds while a
    // scoped router token still receives the exact same 403 for a foreign job as for an absent one.
    for worker_id in 1_000..1_300 {
        register_as(&f.log, worker_id, "w".repeat(60_000), "", "");
    }
    let by_admin = f.location(foreign);
    assert_eq!(by_admin.0, 200, "{}", by_admin.1);

    let refused = get(absent);
    assert_eq!(refused.0, 403, "{}", refused.1);
    assert_eq!(get(foreign), refused);
}

#[test]
fn a_scoped_router_token_is_refused_while_the_job_cannot_be_read() {
    let shard = pack_shard_id(REGION, 0).unwrap();
    let log = SharedShardLog::new(ShardLog::in_memory(shard, TERM));
    // A log address that closes every connection: no read of it succeeds.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let unreadable = listener.local_addr().unwrap();
    std::thread::spawn(move || listener.incoming().for_each(drop));
    let f = Fixture::over(log, ApiBackend::RemoteLog(unreadable));
    let job = create(&f.log, 1, 0, [0; 4]);
    let unlisted = create(&f.log, 2, 0, [0; 4]);
    f.api
        .ingress()
        .upsert_route(
            100,
            true,
            &format!("web-a.{DEFAULT_APPS_DOMAIN}"),
            ExposureMode::SharedProxy,
            pool("svc-a", &[job]),
            None,
        )
        .unwrap();
    let issued = f
        .api
        .router_tokens()
        .issue(100, "svc-a", "router", 1)
        .unwrap();
    let get = |job: JobId| {
        f.request(
            "GET",
            &format!("/internal/v1/locations/{job}"),
            Some(&issued.token),
        )
    };

    let by_admin = f.location(job);
    assert_eq!(by_admin.0, 503, "{}", by_admin.1);
    let refused = get(unlisted);
    assert_eq!(refused.0, 403, "{}", refused.1);
    assert_eq!(get(job), refused);
}

#[test]
fn a_worker_id_is_looked_up_only_in_the_jobs_shard() {
    let far = pack_shard_id(63, 0).unwrap();
    let near = pack_shard_id(REGION, 0).unwrap();
    let far_log = SharedShardLog::new(ShardLog::in_memory(far, TERM));
    let near_log = SharedShardLog::new(ShardLog::in_memory(near, TERM));
    let api = admin_api(ApiBackend::EmbeddedMultiShard(vec![
        (near, near_log.clone()),
        (far, far_log.clone()),
    ]));

    // Each shard's scheduler numbers its own workers, so both have a worker 1.
    register(&far_log, 1, "10.0.63.1:9000", "10.0.63.1:7000");
    register(&near_log, 1, "10.0.3.1:9000", "10.0.3.1:7000");
    let job = create(&far_log, 1, 0, [0; 4]);
    place(&far_log, job, 1, 1, home(job));

    let (status, body) = locate(&api, job);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(r#""tunnel_addr":"10.0.63.1:7000""#), "{body}");
    assert!(body.contains(r#""region_id":63,"#), "{body}");

    far_log.unregister_worker(1);
    let (status, body) = locate(&api, job);
    assert_eq!(
        status, 503,
        "another shard's worker 1 is not this job's: {body}"
    );
    assert!(body.contains(r#""error":"worker_not_found""#), "{body}");
}

#[test]
fn a_job_of_a_shard_this_api_does_not_serve_is_unavailable_not_absent() {
    let near = pack_shard_id(REGION, 0).unwrap();
    let log = SharedShardLog::new(ShardLog::in_memory(near, TERM));
    let api = admin_api(ApiBackend::EmbeddedMultiShard(vec![(near, log)]));

    let elsewhere = JobId::new(pack_shard_id(REGION, 1).unwrap(), 1);
    let (status, body) = locate(&api, elsewhere);
    assert_eq!(status, 503, "{body}");
    assert!(body.contains(r#""error":"service_unavailable""#), "{body}");
}

#[test]
fn a_shard_with_several_log_endpoints_is_unavailable_since_either_may_lag() {
    let shard = pack_shard_id(REGION, 0).unwrap();
    let ahead = SharedShardLog::new(ShardLog::in_memory(shard, TERM));
    let behind = SharedShardLog::new(ShardLog::in_memory(shard, TERM));
    register(&ahead, 77, "", "10.0.0.7:7000");
    let job = create(&ahead, 1, 0, [0; 4]);
    place(&ahead, job, 77, 7, home(job));
    let ahead = LogServer::bind("127.0.0.1:0", ahead).unwrap();
    let third = LogServer::bind("127.0.0.1:0", behind.clone()).unwrap();
    let behind = LogServer::bind("127.0.0.1:0", behind).unwrap();
    let backend = |addrs| {
        ApiBackend::MultiShard(MultiShardConfig::new(vec![ShardEndpoint::replicated(
            shard, addrs,
        )]))
    };

    for addrs in [
        vec![ahead.local_addr(), behind.local_addr()],
        vec![behind.local_addr(), ahead.local_addr()],
        vec![ahead.local_addr(), behind.local_addr(), third.local_addr()],
    ] {
        let (status, body) = locate(&admin_api(backend(addrs)), job);
        assert_eq!(status, 503, "{body}");
        assert!(body.contains(r#""error":"service_unavailable""#), "{body}");
    }

    let (status, body) = locate(&admin_api(backend(vec![ahead.local_addr()])), job);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(r#""epoch":7,"#), "{body}");
}

#[test]
fn one_log_does_not_answer_for_another_shards_job() {
    let own = pack_shard_id(REGION, 2).unwrap();
    let log = SharedShardLog::new(ShardLog::in_memory(own, TERM));
    register(&log, 77, "", "10.0.0.7:7000");
    let job = create(&log, 1, 0, [0; 4]);
    place(&log, job, 77, 1, home(job));
    // The same sequence in another shard, of this region and with this shard's number in
    // another region: this log has no such job, and cannot say it is absent.
    let foreign = [pack_shard_id(REGION, 3), pack_shard_id(63, 2)]
        .map(|shard| JobId::new(shard.unwrap(), job.sequence));

    let server = LogServer::bind("127.0.0.1:0", log.clone()).unwrap();
    for backend in [
        ApiBackend::EmbeddedLog(log),
        ApiBackend::RemoteLog(server.local_addr()),
    ] {
        let api = admin_api(backend);
        let (status, body) = locate(&api, job);
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""tunnel_addr":"10.0.0.7:7000""#), "{body}");

        for foreign in foreign {
            let (status, body) = locate(&api, foreign);
            assert_eq!(status, 503, "{foreign}: {body}");
            assert!(body.contains(r#""error":"service_unavailable""#), "{body}");
        }
    }
}

#[test]
fn locations_route_sends_one_query_job_location_rpc_without_listing_workers() {
    use rvisor_infra_log::rpc::{ControlMessage, read_control_frame, write_control_frame};
    use std::sync::{Arc, Mutex};

    let shard = pack_shard_id(REGION, 0).unwrap();
    let log = SharedShardLog::new(ShardLog::in_memory(shard, TERM));
    register(&log, 77, "10.0.0.7:9000", "10.0.0.7:7000");
    let job = create_for(&log, 100, 1, 0, [0; 4]);
    place(&log, job, 77, 1, home(job));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let spy_addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<ControlMessage>::new()));
    let seen_srv = Arc::clone(&seen);
    let log_srv = log.clone();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    listener.set_nonblocking(true).unwrap();
    let srv = std::thread::spawn(move || {
        while !stop_srv.load(std::sync::atomic::Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                    while let Ok((hdr, msg)) = read_control_frame(&mut stream) {
                        seen_srv.lock().unwrap().push(msg.clone());
                        let reply = log_srv.handle_control_message(msg).unwrap();
                        if write_control_frame(&mut stream, hdr.correlation_id, &reply).is_err() {
                            break;
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break,
            }
        }
    });

    let f = Fixture::over(log, ApiBackend::RemoteLog(spy_addr));
    f.api
        .ingress()
        .upsert_route(
            100,
            true,
            &format!("one-rtt.{DEFAULT_APPS_DOMAIN}"),
            ExposureMode::SharedProxy,
            pool("svc-one-rtt", &[job]),
            None,
        )
        .unwrap();
    let issued = f
        .api
        .router_tokens()
        .issue(100, "svc-one-rtt", "router", 1)
        .unwrap();

    // Admin lookup sends exactly one QueryJobLocation frame.
    let (status, body) = f.location(job);
    assert_eq!(status, 200, "{body}");
    {
        let mut msgs = seen.lock().unwrap();
        assert_eq!(
            *msgs,
            vec![ControlMessage::QueryJobLocation { job_id: job }]
        );
        msgs.clear();
    }

    // Scoped router token lookup also sends exactly one QueryJobLocation frame.
    let (status, body) = f.request(
        "GET",
        &format!("/internal/v1/locations/{job}"),
        Some(&issued.token),
    );
    assert_eq!(status, 200, "{body}");
    {
        let msgs = seen.lock().unwrap();
        assert_eq!(
            *msgs,
            vec![ControlMessage::QueryJobLocation { job_id: job }]
        );
    }

    stop.store(true, std::sync::atomic::Ordering::Release);
    let _ = srv.join();
}

#[test]
fn worker_svid_mtls_location_lookup_is_scoped_to_shared_networks_and_meshes() {
    use std::sync::Arc;

    use rvisor_infra_api::IngressDirectory;
    use rvisor_infra_api::mtls::ApiMtlsConfig;
    use rvisor_infra_svid::{
        DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_ROOT_TTL_SECS, MtlsTcpConnector, PeerPolicy,
        RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TwoLoopAuthority,
        build_mtls_client_config, now_unix_secs,
    };

    const MESH_SHARED: u64 = MESH_ID_BIT | 700;
    const MESH_OTHER: u64 = MESH_ID_BIT | 800;

    let td = "rvisor.internal";
    let region = "us-west";
    let now = now_unix_secs();
    let auth = TwoLoopAuthority::new(
        td,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap authority");
    let bundle = auth.trust_bundle_store();

    let api_id = SvidId::from_role(td, &SvidRole::api(region, "api-loc-1")).unwrap();
    let api_leaf = auth.issue_leaf(&api_id, now - 60, 3600).unwrap();
    let api_resolver = Arc::new(RotatingSvidStore::new(&api_leaf).unwrap());

    let log = SharedShardLog::new(ShardLog::in_memory(0, TERM));
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_api_key(Some(ADMIN.to_owned()))
        .with_ingress_signer_token(Some(SIGNER.to_owned()))
        .with_ingress(IngressDirectory::new(DEFAULT_APPS_DOMAIN).unwrap())
        .with_internal_mtls(
            ApiMtlsConfig::new(td, api_resolver, bundle.clone()).with_region(region),
        ),
    )
    .expect("start mTLS api");

    register_as(&log, 11, "worker-a".to_owned(), "", "10.1.0.11:9001");
    register_as(&log, 12, "worker-b".to_owned(), "", "10.1.0.12:9002");

    // Job A on worker-a in MESH_SHARED; Job B_shared on worker-b in MESH_SHARED;
    // Job B_unrelated on worker-b in MESH_OTHER (different tenant/mesh).
    let job_a = create_for(&log, 100, 1, 0, [MESH_SHARED, 0, 0, 0]);
    place(&log, job_a, 11, 1, job_a.private_network_id().unwrap());

    let job_b_shared = create_for(&log, 100, 2, 0, [MESH_SHARED, 0, 0, 0]);
    place(
        &log,
        job_b_shared,
        12,
        1,
        job_b_shared.private_network_id().unwrap(),
    );

    let job_b_unrelated = create_for(&log, 200, 3, 0, [MESH_OTHER, 0, 0, 0]);
    place(
        &log,
        job_b_unrelated,
        12,
        1,
        job_b_unrelated.private_network_id().unwrap(),
    );

    let make_mtls_client = |role: SvidRole| -> MtlsTcpConnector {
        let id = SvidId::from_role(td, &role).unwrap();
        let leaf = auth.issue_leaf(&id, now - 60, 3600).unwrap();
        let resolver = Arc::new(RotatingSvidStore::new(&leaf).unwrap());
        let cfg = build_mtls_client_config(
            resolver,
            bundle.clone(),
            PeerPolicy::roles_in_trust_domain(td, [SvidRoleKind::Api]),
        )
        .unwrap();
        MtlsTcpConnector::new(cfg)
            .with_connect_timeout(Duration::from_secs(5))
            .with_handshake_timeout(Duration::from_secs(5))
    };

    let mtls_get = |conn: &MtlsTcpConnector, path: &str, token: Option<&str>| -> (u16, String) {
        let mut stream = conn
            .connect(api.internal_addr(), td)
            .expect("mTLS connect internal");
        let auth_hdr = match token {
            Some(t) => format!("Authorization: Bearer {t}\r\n"),
            None => String::new(),
        };
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\n{auth_hdr}Accept: application/json\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut raw = String::new();
        let _ = stream.read_to_string(&mut raw);
        let (head, body) = raw.split_once("\r\n\r\n").expect("http response");
        let status = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        (status, body.to_owned())
    };

    let worker_a_conn = make_mtls_client(SvidRole::worker(region, "worker-a"));
    let sched_conn = make_mtls_client(SvidRole::scheduler(region, "sched-1"));
    let edge_conn = make_mtls_client(SvidRole::edge(region, "edge-1"));

    // 1. Worker A can query job_b_shared (shares MESH_SHARED with job_a on worker-a) without bearer token.
    let (status, body) = mtls_get(
        &worker_a_conn,
        &format!("/internal/v1/locations/{job_b_shared}"),
        None,
    );
    assert_eq!(status, 200, "shared-mesh lookup must succeed: {body}");
    assert!(body.contains(r#""worker_id":12"#), "{body}");
    assert!(body.contains(r#""tunnel_addr":"10.1.0.12:9002""#), "{body}");

    // 2. Worker A can query job_a hosted on itself without bearer token.
    let (status, body) = mtls_get(
        &worker_a_conn,
        &format!("/internal/v1/locations/{job_a}"),
        None,
    );
    assert_eq!(status, 200, "self-hosted lookup must succeed: {body}");
    assert!(body.contains(r#""worker_id":11"#), "{body}");

    // 3. Worker A gets 403 for unrelated tenant/mesh job on worker-b.
    let (status, body) = mtls_get(
        &worker_a_conn,
        &format!("/internal/v1/locations/{job_b_unrelated}"),
        None,
    );
    assert_eq!(status, 403, "unrelated job must be 403: {body}");

    // 4. Worker A gets fail-closed 403 (not 404) for a nonexistent job ID.
    let absent = JobId::new(0, 999_999);
    let (status, body) = mtls_get(
        &worker_a_conn,
        &format!("/internal/v1/locations/{absent}"),
        None,
    );
    assert_eq!(status, 403, "absent job must fail closed with 403: {body}");

    // 5. Worker SVID without bearer token cannot access non-location internal endpoints.
    let (status, body) = mtls_get(&worker_a_conn, "/internal/v1/ingress/version", None);
    assert_eq!(
        status, 401,
        "non-location route must require bearer token: {body}"
    );

    // 6. Non-worker SVID role (Scheduler) without bearer token is rejected with 403.
    let (status, body) = mtls_get(
        &sched_conn,
        &format!("/internal/v1/locations/{job_b_shared}"),
        None,
    );
    assert_eq!(status, 403, "non-worker SVID role must be rejected: {body}");

    // 7. Existing ingress signer token path continues working unchanged over mTLS.
    let (status, body) = mtls_get(
        &edge_conn,
        &format!("/internal/v1/locations/{job_b_unrelated}"),
        Some(SIGNER),
    );
    assert_eq!(
        status, 200,
        "signer token over mTLS must still work: {body}"
    );
    assert!(body.contains(r#""worker_id":12"#), "{body}");
}
