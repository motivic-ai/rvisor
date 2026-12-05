#![forbid(unsafe_code)]

#[path = "support/live_api.rs"]
mod live_api;

use std::net::{SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use live_api::{ADMIN, LiveApi};
use rvisor_infra_edge::api_client::ApiClientConfig;
use rvisor_infra_edge::location_directory::{
    ApiLocationDirectory, DEFAULT_MAX_STALE, LocationDirectoryConfig,
};
use rvisor_infra_edge::router::{LocationLookup, LookupResult, SandboxLocation};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{LogServer, ShardLog, SharedShardLog};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, ExitReason, ExitRecord,
    HashAlgorithm, HostArch, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, LeaderTerm,
    LeaseTerm, PlacementEpoch, PlacementRecord, PreemptionOutcome, RECORD_VERSION, WorkerId,
    pack_shard_id,
};

const SIGNER: &str = "test-location-signer";
const TERM: LeaderTerm = LeaderTerm(1);
const WAIT: Duration = Duration::from_secs(5);
const REFRESH_AFTER: Duration = Duration::from_secs(1);

struct Fixture {
    api: LiveApi,
    server: LogServer,
    job: JobId,
    now: Arc<Mutex<Instant>>,
}

impl Fixture {
    fn new() -> Self {
        Self::with_signer(None)
    }

    fn with_signer(signer: Option<&str>) -> Self {
        let shard = pack_shard_id(3, 0).unwrap();
        let log = SharedShardLog::new(ShardLog::in_memory(shard, TERM));
        let server = LogServer::bind("127.0.0.1:0", log.clone()).unwrap();
        let api = LiveApi::start(server.local_addr(), signer);
        let job = create(&log, 100, 1);
        Self {
            api,
            server,
            job,
            now: Arc::new(Mutex::new(Instant::now())),
        }
    }

    fn directory(&self, key: Option<&str>) -> ApiLocationDirectory {
        let mut client = ApiClientConfig::new(self.api.internal_addr);
        if let Some(key) = key {
            client = client.with_bearer_token(key);
        }
        self.directory_with_client(client)
    }

    fn signer_directory(&self, token: &str) -> ApiLocationDirectory {
        let client = ApiClientConfig::new(self.api.internal_addr).with_ingress_signer_token(token);
        self.directory_with_client(client)
    }

    fn directory_with_client(&self, client: ApiClientConfig) -> ApiLocationDirectory {
        let now = self.now.clone();
        ApiLocationDirectory::with_clock(
            client.with_timeouts(WAIT, WAIT),
            LocationDirectoryConfig {
                refresh_after: REFRESH_AFTER,
                ..Default::default()
            },
            move || *now.lock().unwrap(),
        )
        .unwrap()
    }

    fn advance_to_refresh(&self) {
        *self.now.lock().unwrap() += REFRESH_AFTER;
    }

    fn register(&self, worker_id: WorkerId, addr: Option<SocketAddr>) {
        self.server.shared_log().register_worker(WorkerSummary {
            worker_id,
            identity: format!("worker-{worker_id}"),
            tunnel_addr: addr.map(|a| a.to_string()).unwrap_or_default(),
            spiffe_uri: String::new(),
            listen_addr: String::new(),
            arch: HostArch::X86_64,
            lease_term: LeaseTerm(1),
            total_cpu_millis: 1000,
            free_cpu_millis: 1000,
            total_memory_mib: 512,
            free_memory_mib: 512,
            reclaimable: false,
            draining: false,
            active_jobs: 0,
        });
    }

    fn assign(&self, worker_id: WorkerId, epoch: PlacementEpoch, network_id: u64) {
        self.assign_job(self.job, worker_id, epoch, network_id);
    }

    fn assign_job(&self, job: JobId, worker_id: WorkerId, epoch: PlacementEpoch, network_id: u64) {
        self.server
            .shared_log()
            .append_placement(
                TERM,
                PlacementRecord::assigned(job, worker_id, Attempt(1), epoch, network_id, 0, 1000),
            )
            .unwrap();
    }

    fn place(&self, worker_id: WorkerId, epoch: u64) -> SandboxLocation {
        let worker_addr = tunnel_addr();
        self.register(worker_id, Some(worker_addr));
        let network_id = self.job.private_network_id().unwrap();
        let epoch = PlacementEpoch(epoch);
        self.assign(worker_id, epoch, network_id);
        SandboxLocation {
            job_id: self.job,
            worker_id,
            worker_addr,
            region_id: self.job.region_id().into(),
            epoch,
            network_id,
        }
    }

    fn exit(&self, placement: &SandboxLocation) {
        self.server
            .shared_log()
            .append_exit(
                TERM,
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: self.job,
                    reason: ExitReason::Exited,
                    worker_id: placement.worker_id,
                    epoch: placement.epoch,
                    attempt: Attempt(1),
                    exit_code: 0,
                    exited_at_unix_ms: 2000,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
            )
            .unwrap();
    }

    fn location_response(&self, key: Option<&str>) -> (u16, String) {
        self.api.internal_request(
            "GET",
            &format!("/internal/v1/locations/{}", self.job),
            key,
            "",
        )
    }

    fn expect_lookup(&self, dir: &ApiLocationDirectory, expected: LookupResult<SandboxLocation>) {
        self.expect_job_lookup(self.job, dir, expected);
    }

    fn expect_job_lookup(
        &self,
        job: JobId,
        dir: &ApiLocationDirectory,
        expected: LookupResult<SandboxLocation>,
    ) {
        let deadline = Instant::now() + WAIT;
        loop {
            let actual = dir.lookup_location(job);
            if actual == expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "expected {expected:?}, got {actual:?}, stats: {:?}",
                dir.stats()
            );
            thread::yield_now();
        }
    }

    fn expect_failed_fetch(&self, key: Option<&str>) {
        let dir = self.directory(key);
        self.expect_lookup(&dir, LookupResult::NotFound);
        let stats = dir.stats();
        assert_eq!(stats.fetches_failed, 1);
        assert_eq!(stats.hits, 0);
    }
}

fn tunnel_addr() -> SocketAddr {
    UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

fn create(log: &SharedShardLog, tenant_id: u64, request: u8) -> JobId {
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
        spec_digest: [1; 32],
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
    log.append_create(Some(TERM), create, 1000).unwrap().job_id
}

#[test]
fn placed_job_resolves_to_its_registered_tunnel_and_placement() {
    let f = Fixture::new();
    let placed = f.place(77, 42);
    f.expect_lookup(&f.directory(Some(ADMIN)), LookupResult::Found(placed));
}

#[test]
fn created_job_without_placement_counts_as_not_found() {
    let f = Fixture::new();
    let (status, body) = f.location_response(Some(ADMIN));
    assert_eq!(status, 404, "{body}");
    assert!(body.contains(r#""error":"not_placed""#), "{body}");

    let dir = f.directory(Some(ADMIN));
    f.expect_lookup(&dir, LookupResult::NotFound);
    assert_eq!(dir.stats().fetches_not_found, 1);
}

#[test]
fn placement_with_another_network_fails_the_fetch() {
    let f = Fixture::new();
    f.register(77, Some(tunnel_addr()));
    f.assign(
        77,
        PlacementEpoch(42),
        f.job.private_network_id().unwrap() ^ 1,
    );
    let (status, body) = f.location_response(Some(ADMIN));
    assert_eq!(status, 409, "{body}");
    assert!(
        body.contains(r#""error":"incompatible_placement""#),
        "{body}"
    );
    f.expect_failed_fetch(Some(ADMIN));
}

#[test]
fn worker_without_a_tunnel_address_fails_the_fetch() {
    let f = Fixture::new();
    f.register(77, None);
    f.assign(77, PlacementEpoch(42), f.job.private_network_id().unwrap());
    let (status, body) = f.location_response(Some(ADMIN));
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("\"tunnel_addr\""), "{body}");
    f.expect_failed_fetch(Some(ADMIN));
}

#[test]
fn tenant_key_cannot_resolve_its_own_job() {
    let f = Fixture::new();
    let key = f.api.tenant_key();
    f.place(77, 42);
    let (status, body) = f.location_response(Some(&key));
    assert_eq!(status, 403, "{body}");
    f.expect_failed_fetch(Some(&key));
}

#[test]
fn request_without_a_credential_cannot_resolve_a_placed_job() {
    let f = Fixture::new();
    f.place(77, 42);
    let (status, body) = f.location_response(None);
    assert_eq!(status, 401, "{body}");
    f.expect_failed_fetch(None);
}

#[test]
fn refresh_after_exit_replaces_the_cached_location_with_not_found() {
    let f = Fixture::new();
    let dir = f.directory(Some(ADMIN));
    let placed = f.place(77, 42);
    f.expect_lookup(&dir, LookupResult::Found(placed.clone()));
    f.exit(&placed);
    f.advance_to_refresh();
    f.expect_lookup(&dir, LookupResult::NotFound);
    assert_eq!(dir.stats().fetches_not_found, 1);
}

#[test]
fn refresh_after_replacement_finds_the_new_worker_and_epoch() {
    let f = Fixture::new();
    let dir = f.directory(Some(ADMIN));
    f.expect_lookup(&dir, LookupResult::Found(f.place(77, 42)));
    let moved = f.place(78, 43);
    f.advance_to_refresh();
    f.expect_lookup(&dir, LookupResult::Found(moved));
}

#[test]
fn signer_token_resolves_a_placed_job_and_counts_an_unplaced_job_as_not_found() {
    let f = Fixture::with_signer(Some(SIGNER));
    let dir = f.signer_directory(SIGNER);
    f.expect_lookup(&dir, LookupResult::NotFound);
    assert_eq!(dir.stats().fetches_not_found, 1);

    let placed = f.place(77, 42);
    f.expect_lookup(&f.signer_directory(SIGNER), LookupResult::Found(placed));
}

#[test]
fn wrong_signer_token_fails_the_fetch() {
    let f = Fixture::with_signer(Some(SIGNER));
    f.place(77, 42);
    let wrong = "test-wrong-location-signer";
    let (status, body) = f.location_response(Some(wrong));
    assert_eq!(status, 401, "{body}");
    let dir = f.signer_directory(wrong);
    f.expect_lookup(&dir, LookupResult::NotFound);
    assert_eq!(dir.stats().fetches_failed, 1);
}

#[test]
fn scoped_router_token_resolves_only_while_its_listed_job_is_placed() {
    let f = Fixture::new();
    f.api.write_pool("svc-a", &[f.job]);
    let token = f.api.router_token("svc-a");
    let dir = f.directory(Some(&token));
    let placed = f.place(77, 42);
    f.expect_lookup(&dir, LookupResult::Found(placed.clone()));
    f.exit(&placed);
    f.advance_to_refresh();
    f.expect_lookup(&dir, LookupResult::NotFound);
    assert_eq!(dir.stats().fetches_not_found, 1);
}

#[test]
fn scoped_router_refuses_unlisted_other_service_and_foreign_tenant_jobs_identically() {
    let f = Fixture::new();
    let log = f.server.shared_log();
    let unlisted = f.job;
    let other_service = create(log, 100, 2);
    let foreign_tenant = create(log, 200, 3);
    let placed = f.place(77, 42);
    for job in [other_service, foreign_tenant] {
        f.assign_job(
            job,
            77,
            PlacementEpoch(42),
            job.private_network_id().unwrap(),
        );
    }
    f.api.write_pool("svc-a", &[foreign_tenant]);
    f.api.write_pool("svc-b", &[other_service]);
    let token = f.api.router_token("svc-a");
    let refused = f.location_response(Some(&token));
    assert_eq!(refused.0, 403, "{}", refused.1);
    let dir = f.directory(Some(&token));
    for job in [unlisted, other_service, foreign_tenant] {
        let path = format!("/internal/v1/locations/{job}");
        let response = f.api.internal_request("GET", &path, Some(&token), "");
        assert_eq!(response, refused, "GET {path}");
        f.expect_job_lookup(job, &dir, LookupResult::NotFound);
    }
    assert_eq!(dir.stats().fetches_failed, 3);
    assert_eq!(dir.stats().hits, 0);

    let other_token = f.api.router_token("svc-b");
    f.expect_job_lookup(
        other_service,
        &f.directory(Some(&other_token)),
        LookupResult::Found(SandboxLocation {
            job_id: other_service,
            network_id: other_service.private_network_id().unwrap(),
            ..placed
        }),
    );
}

#[test]
fn scoped_bearer_token_is_sent_when_a_signer_token_is_also_configured() {
    let f = Fixture::with_signer(Some(SIGNER));
    let placed = f.place(77, 42);
    f.api.write_pool("svc-a", &[]);
    let token = f.api.router_token("svc-a");
    let both = || {
        let client = ApiClientConfig::new(f.api.internal_addr)
            .with_bearer_token(token.as_str())
            .with_ingress_signer_token(SIGNER);
        f.directory_with_client(client)
    };
    let dir = both();
    f.expect_lookup(&dir, LookupResult::NotFound);
    assert_eq!(dir.stats().fetches_failed, 1);
    f.expect_lookup(
        &f.signer_directory(SIGNER),
        LookupResult::Found(placed.clone()),
    );

    f.api.write_pool("svc-a", &[f.job]);
    f.expect_lookup(&both(), LookupResult::Found(placed));
}

#[test]
fn scoped_router_refused_refresh_serves_the_cached_location_only_to_the_stale_limit() {
    let f = Fixture::new();
    f.api.write_pool("svc-a", &[f.job]);
    let token = f.api.router_token("svc-a");
    let dir = f.directory(Some(&token));
    let placed = f.place(77, 42);
    f.expect_lookup(&dir, LookupResult::Found(placed.clone()));

    f.api.write_pool("svc-a", &[]);
    let (status, body) = f.location_response(Some(&token));
    assert_eq!(status, 403, "{body}");
    f.advance_to_refresh();
    dir.lookup_location(f.job);
    let deadline = Instant::now() + WAIT;
    while dir.stats().fetches_failed == 0 {
        assert!(Instant::now() < deadline, "waiting for the refused refresh");
        thread::yield_now();
    }
    assert_eq!(
        dir.lookup_location(f.job),
        LookupResult::Found(placed.clone())
    );

    let tick = Duration::from_nanos(1);
    *f.now.lock().unwrap() += DEFAULT_MAX_STALE - REFRESH_AFTER - tick;
    assert_eq!(
        dir.lookup_location(f.job),
        LookupResult::Found(placed.clone())
    );
    *f.now.lock().unwrap() += tick;
    f.expect_lookup(&dir, LookupResult::NotFound);
    assert_eq!(dir.lookup_location(f.job), LookupResult::NotFound);
}
