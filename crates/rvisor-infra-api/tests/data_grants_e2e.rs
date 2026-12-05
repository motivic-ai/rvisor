#![forbid(unsafe_code)]

//! End-to-end integration tests for Wave 3B Deliverable D10 (`#2116`, `#1606`):
//!
//! 1. Worker mTLS join to `rvisor-infra-scheduler` persists the verified `spiffe://` URI in
//!    `rvisor-infra-log` and surfaces it on `/internal/v1/workers` and `/internal/v1/locations/<id>`,
//!    while workers without a persisted `spiffe://` URI fail closed on grant issuance.
//! 2. Job-scoped `DataGrant` minted by `rvisor-infra-api` verifies with `DataGrantVerifier` and
//!    is accepted by a real mTLS `rvisor-infra-data` server when presented by the hosting worker's
//!    SVID, while another worker's SVID presenting the exact same grant is refused (`Unauthorized`).
//! 3. Re-placement / move to a new epoch and worker invalidates the old grant (`FencingTokenStale`
//!    / holder mismatch) and requires a fresh grant bound to the new worker's SPIFFE URI.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_common::base64::decode_std;
use rvisor_infra_api::tenancy::{TenantRecord, TenantRegistry, TierQuota};
use rvisor_infra_api::{ApiBackend, ApiConfig, ApiServer, TenantQuotaMode};
use rvisor_infra_data::{
    BoundAddress, CreateOrOpenReq, DEFAULT_DATA_CLIENT_ROLES, DEFAULT_DATA_SVID_SHARD, DataClient,
    DataError, DataServer, DataServerHandle, DataService, DataServiceConfig, LocalWalDataLog,
    ObjectKind, SystemClock,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{LogClient, LogServer, ShardLog, SharedShardLog};
use rvisor_infra_scheduler::wire::read_worker_frame_after_magic;
use rvisor_infra_scheduler::{
    SchedulerConfig, SchedulerMtlsConfig, SchedulerServer, WorkerMtlsConnector,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, DataGrantIssuer,
    DataGrantKeyPair, DataGrantVerifier, PeerPolicy, RotatingSvidStore, SvidId, SvidRole,
    SvidRoleKind, TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config,
    now_unix_secs,
};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, FRAME_MAGIC, GpuKind,
    HashAlgorithm, HostArch, HostProbe, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier,
    JoinRequest, LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch, PlacementRecord,
    PreemptionOutcome, RECORD_VERSION, WorkerId, WorkerMessage,
};

const TRUST_DOMAIN: &str = "rvisor.test";
const REGION: &str = "us-east";
const AUDIENCE: &str = "rvisor.test/data";
const ADMIN_KEY: &str = "d10-e2e-admin-key";
const TENANT_A: u64 = 101;
const TENANT_B: u64 = 202;
const KEY_A: &str = "d10-e2e-tenant-a-key";
const KEY_B: &str = "d10-e2e-tenant-b-key";
const TERM: LeaderTerm = LeaderTerm(1);

struct HttpResp {
    status: u16,
    body: String,
}

fn send_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> HttpResp {
    let mut stream = TcpStream::connect(addr).expect("connect api");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes()).expect("write http req");
    stream.flush().expect("flush http req");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read http resp");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, resp_body) = text.split_once("\r\n\r\n").expect("split http head/body");
    let status_line = head.lines().next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("parse status code");
    HttpResp {
        status,
        body: resp_body.to_owned(),
    }
}

fn json_str_field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\":\"");
    let start = body.find(&needle)? + needle.len();
    let rest = &body[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn build_tenants() -> TenantRegistry {
    let reg = TenantRegistry::new();
    for (id, name, key) in [(TENANT_A, "tenant-a", KEY_A), (TENANT_B, "tenant-b", KEY_B)] {
        let mut t = TenantRecord::new(id, name.to_owned(), TenantQuotaMode::HomeShard);
        t.on_demand = TierQuota::unlimited();
        t.spot = TierQuota::unlimited();
        reg.create_tenant(t).unwrap();
        reg.register_api_key(id, "primary", key).unwrap();
    }
    reg
}

fn new_authority() -> Arc<TwoLoopAuthority> {
    Arc::new(
        TwoLoopAuthority::new(
            TRUST_DOMAIN,
            now_unix_secs(),
            DEFAULT_ROOT_TTL_SECS,
            DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("new TwoLoopAuthority"),
    )
}

fn worker_uri(id: &str) -> String {
    SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, id))
        .unwrap()
        .to_spiffe_uri()
}

fn make_probe() -> HostProbe {
    HostProbe {
        arch: HostArch::X86_64,
        cpu_feature_fingerprint: [0x11; 32],
        total_memory_mib: 16_384,
        total_cpu_millis: 8_000,
        has_kvm: false,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable: false,
        reclaim_notice_ms: 0,
        gpu_count: 0,
        kernel_major: 6,
        kernel_minor: 12,
        page_size_bytes: 4096,
        user_va_bits: 48,
        gpu_classes: Vec::new(),
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        warden_build_digest: [0; 32],
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    }
}

fn join_mtls_worker(
    authority: &TwoLoopAuthority,
    sched_addr: SocketAddr,
    svid_worker_id: &str,
    raw_identity: &str,
    listen_addr: &str,
) -> (WorkerId, rvisor_infra_svid::MtlsClientStream) {
    let svid = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, svid_worker_id)).unwrap();
    let leaf = authority
        .issue_leaf(&svid, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).unwrap());
    let connector = WorkerMtlsConnector::new(
        TRUST_DOMAIN,
        REGION,
        resolver,
        authority.trust_bundle_store(),
    )
    .expect("build WorkerMtlsConnector");
    let (mut stream, _sched_peer) = connector.connect(sched_addr).expect("worker mTLS connect");
    stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .get_ref()
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    let join = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: raw_identity.into(),
        listen_addr: listen_addr.into(),
        tunnel_addr: String::new(),
        probe: make_probe(),
    });
    let frame = join.encode_frame(1).expect("encode JoinRequest");
    stream.write_all(&frame).expect("write JoinRequest");
    stream.flush().expect("flush JoinRequest");

    let mut magic = [0u8; 4];
    stream
        .read_exact(&mut magic)
        .expect("read JoinResponse magic");
    assert_eq!(magic, FRAME_MAGIC);
    let (_hdr, msg) = read_worker_frame_after_magic(&mut stream, magic).expect("read JoinResponse");
    let worker_id = match msg {
        WorkerMessage::JoinResponse(resp) => resp.worker_id,
        other => panic!("expected JoinResponse, got {other:?}"),
    };
    (worker_id, stream)
}

fn wait_for_registered_worker(log_addr: SocketAddr, worker_id: WorkerId) -> WorkerSummary {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut cli = LogClient::connect(log_addr, Duration::from_secs(2)).expect("connect log");
        let workers = cli.list_workers().expect("list_workers");
        if let Some(w) = workers.into_iter().find(|w| w.worker_id == worker_id) {
            return w;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for worker {worker_id} to register in log"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn append_placed_job(
    log: &SharedShardLog,
    tenant_id: u64,
    req_byte: u8,
    worker_id: WorkerId,
    epoch: u64,
) -> JobId {
    let req = JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 0,
        tenant_id,
        request_id: [req_byte; 16],
        manifest_digest: [0; 32],
        spec_digest: [0x22; 32],
        cpu_millis: 1_000,
        memory_mib: 512,
        gpu_count: 0,
        gpu_kind: GpuKind::ANY,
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
        environment_id: 0,
        mesh_ids: [0; 4],
        batch_start_deadline_unix_ms: 0,
        attribution_id: [0; 16],
        expected_incarnation: 0,
        origin_request_id: [0; 16],
    };
    let created = log.append_create(None, req, 1_750_000_000_000).unwrap();
    let job_id = created.job_id;
    let placement = PlacementRecord::assigned(
        job_id,
        worker_id,
        Attempt(1),
        PlacementEpoch(epoch),
        job_id.private_network_id().unwrap(),
        0,
        1_750_000_000_001,
    );
    log.append_placement(TERM, placement).unwrap();
    job_id
}

fn start_mtls_scheduler(authority: &TwoLoopAuthority, log_addr: SocketAddr) -> SchedulerServer {
    let sched_svid =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::scheduler(REGION, "sched-1")).unwrap();
    let sched_leaf = authority
        .issue_leaf(&sched_svid, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let sched_resolver = Arc::new(RotatingSvidStore::new(&sched_leaf).unwrap());
    let mut cfg = SchedulerConfig::remote("127.0.0.1:0", log_addr.to_string());
    cfg.mtls = Some(SchedulerMtlsConfig::new(
        TRUST_DOMAIN,
        REGION,
        sched_resolver,
        authority.trust_bundle_store(),
    ));
    SchedulerServer::start(cfg).expect("start mTLS scheduler")
}

struct LiveDataNode {
    authority: Arc<TwoLoopAuthority>,
    addr: SocketAddr,
    _handle: DataServerHandle,
}

impl LiveDataNode {
    fn start(authority: Arc<TwoLoopAuthority>, verifier: DataGrantVerifier) -> Self {
        let clock = Arc::new(SystemClock::new());
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig {
                    region_name: REGION.into(),
                    region_id: 1,
                    ..DataServiceConfig::default()
                },
                Arc::new(LocalWalDataLog::in_memory()),
                Arc::new(MemoryStore::new()),
                clock,
            )
            .unwrap(),
        );
        assert!(svc.require_grants(verifier, AUDIENCE));

        let data_svid = SvidId::from_role(
            TRUST_DOMAIN,
            &SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, "data-1"),
        )
        .unwrap();
        let data_leaf = authority
            .issue_leaf(&data_svid, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        let server_cfg = build_mtls_server_config(
            Arc::new(RotatingSvidStore::new(&data_leaf).unwrap()),
            authority.trust_bundle_store(),
            PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, DEFAULT_DATA_CLIENT_ROLES),
        )
        .unwrap();

        let handle = DataServer::bind_tcp_tls("127.0.0.1:0", svc, server_cfg)
            .unwrap()
            .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
            .spawn();
        let addr = match handle.bound_addr() {
            BoundAddress::Tcp(addr) => *addr,
            #[cfg(unix)]
            BoundAddress::Unix(path) => panic!("expected TCP, got {}", path.display()),
        };
        Self {
            authority,
            addr,
            _handle: handle,
        }
    }

    fn connect(&self, role: &SvidRole) -> DataClient {
        let svid = SvidId::from_role(TRUST_DOMAIN, role).unwrap();
        let leaf = self
            .authority
            .issue_leaf(&svid, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        let client_cfg = build_mtls_client_config(
            Arc::new(RotatingSvidStore::new(&leaf).unwrap()),
            self.authority.trust_bundle_store(),
            PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, [SvidRoleKind::Log]),
        )
        .unwrap();
        let client = DataClient::connect_tcp_tls_default_name(self.addr, client_cfg).unwrap();
        let timeout = Some(Duration::from_secs(10));
        client.set_timeouts(timeout, timeout).unwrap();
        client
    }

    fn api(&self) -> DataClient {
        self.connect(&SvidRole::api(REGION, "api-1"))
    }

    fn worker(&self, id: &str) -> DataClient {
        self.connect(&SvidRole::worker(REGION, id))
    }
}

#[test]
fn worker_mtls_join_persists_spiffe_uri_and_plaintext_fails_closed() {
    let authority = new_authority();
    let log = SharedShardLog::new(ShardLog::in_memory(0, TERM));
    let log_server = LogServer::bind("127.0.0.1:0", log.clone()).expect("bind log server");
    let sched = start_mtls_scheduler(&authority, log_server.local_addr());

    let keypair = DataGrantKeyPair::generate(11).unwrap();
    let issuer = Arc::new(DataGrantIssuer::new(keypair));
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::RemoteLog(log_server.local_addr()),
        )
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_tenants(build_tenants())
        .with_data_grant_issuer(issuer)
        .with_data_grant_audience(AUDIENCE),
    )
    .expect("start api");

    // 1. Worker joins scheduler over mTLS; exact SPIFFE URI must be persisted in rvisor-infra-log
    //    separately from raw join_req.identity.
    let (w1_id, _w1_stream) = join_mtls_worker(
        &authority,
        sched.local_addr(),
        "w-mtls-1",
        "opaque-host-label-1",
        "127.0.0.1:41001",
    );
    let expected_uri = worker_uri("w-mtls-1");
    let persisted = wait_for_registered_worker(log_server.local_addr(), w1_id);
    assert_eq!(persisted.identity, "opaque-host-label-1");
    assert_eq!(persisted.spiffe_uri, expected_uri);
    drop(sched);
    drop(_w1_stream);

    // 2. Internal workers and locations endpoints expose the persisted SPIFFE URI.
    let admin_auth = format!("Bearer {ADMIN_KEY}");
    let workers_resp = send_http(
        api.internal_addr(),
        "GET",
        "/internal/v1/workers",
        &[
            ("Authorization", &admin_auth),
            ("Accept", "application/json"),
        ],
        "",
    );
    assert_eq!(workers_resp.status, 200, "{}", workers_resp.body);
    assert!(
        workers_resp.body.contains(&expected_uri),
        "expected {expected_uri} in /internal/v1/workers: {}",
        workers_resp.body
    );

    let mtls_job = append_placed_job(&log, TENANT_A, 0x11, w1_id, 1);
    let loc_resp = send_http(
        api.internal_addr(),
        "GET",
        &format!("/internal/v1/locations/{mtls_job}"),
        &[
            ("Authorization", &admin_auth),
            ("Accept", "application/json"),
        ],
        "",
    );
    assert_eq!(loc_resp.status, 200, "{}", loc_resp.body);
    assert_eq!(
        json_str_field(&loc_resp.body, "worker_spiffe_uri"),
        Some(expected_uri.as_str())
    );

    // 3. A worker registered without a persisted SPIFFE URI (e.g. plaintext join) MUST fail
    //    closed on both public and internal DataGrant endpoints (never falling back to worker_id).
    let plain_wid = 9999;
    log.register_worker(WorkerSummary {
        worker_id: plain_wid,
        identity: "worker-plain-9999".into(),
        spiffe_uri: String::new(),
        listen_addr: "127.0.0.1:41999".into(),
        tunnel_addr: String::new(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(1),
        total_cpu_millis: 8_000,
        free_cpu_millis: 8_000,
        total_memory_mib: 16_384,
        free_memory_mib: 16_384,
        reclaimable: false,
        draining: false,
        active_jobs: 0,
    });
    let plain_job = append_placed_job(&log, TENANT_A, 0x22, plain_wid, 1);
    let auth_a = format!("Bearer {KEY_A}");

    for (addr, path, auth) in [
        (
            api.local_addr(),
            format!("/v1/sandboxes/{plain_job}/data-grants"),
            auth_a.as_str(),
        ),
        (
            api.internal_addr(),
            format!("/internal/v1/sandboxes/{plain_job}/data-grants"),
            admin_auth.as_str(),
        ),
    ] {
        let resp = send_http(
            addr,
            "POST",
            &path,
            &[
                ("Authorization", auth),
                ("Content-Type", "application/json"),
                ("Accept", "application/json"),
            ],
            "{}",
        );
        assert_eq!(resp.status, 409, "path={path} body={}", resp.body);
        assert_eq!(
            json_str_field(&resp.body, "error"),
            Some("worker_spiffe_uri_missing")
        );
    }
}

#[test]
fn minted_data_grant_accepted_by_matching_worker_and_rejected_by_other_worker() {
    let authority = new_authority();
    let log = SharedShardLog::new(ShardLog::in_memory(0, TERM));
    let log_server = LogServer::bind("127.0.0.1:0", log.clone()).expect("bind log server");
    let sched = start_mtls_scheduler(&authority, log_server.local_addr());

    let keypair = DataGrantKeyPair::generate(17).unwrap();
    let pub_key = keypair.public_key();
    let verifier = DataGrantVerifier::new([pub_key]);
    let issuer = Arc::new(DataGrantIssuer::new(keypair));
    let data = LiveDataNode::start(Arc::clone(&authority), DataGrantVerifier::new([pub_key]));

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::RemoteLog(log_server.local_addr()),
        )
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_tenants(build_tenants())
        .with_data_grant_issuer(issuer)
        .with_data_grant_audience(AUDIENCE),
    )
    .expect("start api");

    // Join two distinct mTLS workers.
    let (w1_id, _w1_stream) = join_mtls_worker(
        &authority,
        sched.local_addr(),
        "w-1",
        "w-1",
        "127.0.0.1:42001",
    );
    let (w2_id, _w2_stream) = join_mtls_worker(
        &authority,
        sched.local_addr(),
        "w-2",
        "w-2",
        "127.0.0.1:42002",
    );
    wait_for_registered_worker(log_server.local_addr(), w1_id);
    wait_for_registered_worker(log_server.local_addr(), w2_id);
    drop(sched);
    drop(_w1_stream);
    drop(_w2_stream);

    // Create a Counter in tenant-101's namespace on rvisor-infra-data.
    let ns = format!("tenant-{TENANT_A}");
    let mut data_api = data.api();
    let counter_id = data_api
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, &ns, "hits"))
        .unwrap()
        .object_id;

    // Place tenant A's job on w-1 and mint a DataGrant via POST /v1/sandboxes/<job_id>/data-grants.
    let job_id = append_placed_job(&log, TENANT_A, 0x33, w1_id, 1);
    let auth_a = format!("Bearer {KEY_A}");
    let auth_b = format!("Bearer {KEY_B}");
    let req_body = format!(
        r#"{{"ttl_ms":60000,"entries":[{{"object_id":{counter_id},"kind":"counter","ops":["read","write"]}}]}}"#
    );

    // Tenant B cannot mint a grant for Tenant A's sandbox (404).
    let cross_tenant = send_http(
        api.local_addr(),
        "POST",
        &format!("/v1/sandboxes/{job_id}/data-grants"),
        &[
            ("Authorization", &auth_b),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        &req_body,
    );
    assert_eq!(cross_tenant.status, 404, "{}", cross_tenant.body);

    // Tenant A cannot mint a grant for a reserved namespace (403).
    let reserved_resp = send_http(
        api.local_addr(),
        "POST",
        &format!("/v1/sandboxes/{job_id}/data-grants"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        r#"{"namespace":"rvisor.internal"}"#,
    );
    assert_eq!(reserved_resp.status, 403, "{}", reserved_resp.body);

    // Tenant A mints a valid grant bound to w-1's persisted SPIFFE URI.
    let resp = send_http(
        api.local_addr(),
        "POST",
        &format!("/v1/sandboxes/{job_id}/data-grants"),
        &[
            ("Authorization", &auth_a),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        &req_body,
    );
    assert_eq!(resp.status, 200, "{}", resp.body);
    let grant_b64 = json_str_field(&resp.body, "grant_b64").expect("grant_b64");
    let grant_bytes = decode_std(grant_b64).expect("decode grant_b64");
    let decoded = verifier
        .verify(&grant_bytes, (now_unix_secs() as u64) * 1000)
        .expect("DataGrantVerifier verify");
    assert_eq!(decoded.holder, worker_uri("w-1"));
    assert_eq!(decoded.job_id, job_id);
    assert_eq!(decoded.namespace, ns);
    assert_eq!(decoded.audience, AUDIENCE);

    // Matching worker w-1 presents the grant over mTLS to rvisor-infra-data -> ACCEPTED.
    let mut w1_data = data.worker("w-1");
    let handle = w1_data
        .present_grant(&grant_bytes)
        .expect("w-1 present_grant must succeed");
    w1_data.act_under_grant(Some(handle));
    assert_eq!(w1_data.counter_add(counter_id, 7, false).unwrap(), 7);
    assert_eq!(w1_data.counter_get(counter_id, false).unwrap(), 7);

    // Different worker w-2 presents the EXACT SAME grant over mTLS -> REJECTED (Unauthorized).
    let mut w2_data = data.worker("w-2");
    let err = w2_data
        .present_grant(&grant_bytes)
        .expect_err("w-2 presenting w-1's grant must fail");
    assert!(
        matches!(err, DataError::Unauthorized(_)),
        "expected Unauthorized for wrong worker SVID, got {err:?}"
    );
}

#[test]
fn replacement_new_epoch_and_worker_invalidates_old_grant() {
    let authority = new_authority();
    let log = SharedShardLog::new(ShardLog::in_memory(0, TERM));
    let log_server = LogServer::bind("127.0.0.1:0", log.clone()).expect("bind log server");
    let sched = start_mtls_scheduler(&authority, log_server.local_addr());

    let keypair = DataGrantKeyPair::generate(23).unwrap();
    let pub_key = keypair.public_key();
    let issuer = Arc::new(DataGrantIssuer::new(keypair));
    let data = LiveDataNode::start(Arc::clone(&authority), DataGrantVerifier::new([pub_key]));

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::RemoteLog(log_server.local_addr()),
        )
        .with_api_key(Some(ADMIN_KEY.into()))
        .with_tenants(build_tenants())
        .with_data_grant_issuer(issuer)
        .with_data_grant_audience(AUDIENCE),
    )
    .expect("start api");

    let (w1_id, _w1_stream) = join_mtls_worker(
        &authority,
        sched.local_addr(),
        "w-1",
        "w-1",
        "127.0.0.1:43001",
    );
    let (w2_id, _w2_stream) = join_mtls_worker(
        &authority,
        sched.local_addr(),
        "w-2",
        "w-2",
        "127.0.0.1:43002",
    );
    wait_for_registered_worker(log_server.local_addr(), w1_id);
    wait_for_registered_worker(log_server.local_addr(), w2_id);
    drop(sched);
    drop(_w1_stream);
    drop(_w2_stream);

    let ns = format!("tenant-{TENANT_A}");
    let mut data_api = data.api();
    let counter_id = data_api
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            &ns,
            "epoch-ctr",
        ))
        .unwrap()
        .object_id;

    let admin_auth = format!("Bearer {ADMIN_KEY}");
    let req_body = format!(
        r#"{{"ttl_ms":60000,"entries":[{{"object_id":{counter_id},"kind":"counter","ops":["read","write"]}}]}}"#
    );

    // 1. Placement epoch 1 on w-1 -> mint g1 via internal endpoint and mutate counter to 10.
    let job_id = append_placed_job(&log, TENANT_A, 0x44, w1_id, 1);
    let resp1 = send_http(
        api.internal_addr(),
        "POST",
        &format!("/internal/v1/sandboxes/{job_id}/data-grants"),
        &[
            ("Authorization", &admin_auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        &req_body,
    );
    assert_eq!(resp1.status, 200, "{}", resp1.body);
    assert_eq!(
        json_str_field(&resp1.body, "holder"),
        Some(worker_uri("w-1").as_str())
    );
    let g1_bytes = decode_std(json_str_field(&resp1.body, "grant_b64").unwrap()).unwrap();

    let mut w1_data = data.worker("w-1");
    let h1 = w1_data.present_grant(&g1_bytes).expect("w-1 present g1");
    w1_data.act_under_grant(Some(h1));
    assert_eq!(w1_data.counter_add(counter_id, 10, false).unwrap(), 10);

    // 2. Re-place job onto w-2 at epoch 2 -> mint fresh g2 bound to w-2's SPIFFE URI.
    let placement2 = PlacementRecord::assigned(
        job_id,
        w2_id,
        Attempt(2),
        PlacementEpoch(2),
        job_id.private_network_id().unwrap(),
        0,
        1_750_000_000_010,
    );
    log.append_placement(TERM, placement2).unwrap();

    let resp2 = send_http(
        api.internal_addr(),
        "POST",
        &format!("/internal/v1/sandboxes/{job_id}/data-grants"),
        &[
            ("Authorization", &admin_auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        &req_body,
    );
    assert_eq!(resp2.status, 200, "{}", resp2.body);
    assert_eq!(
        json_str_field(&resp2.body, "holder"),
        Some(worker_uri("w-2").as_str())
    );
    let g2_bytes = decode_std(json_str_field(&resp2.body, "grant_b64").unwrap()).unwrap();

    // w-2 presents g2 -> succeeds, observes committed value 10, raises fence to epoch 2, adds 15.
    let mut w2_data = data.worker("w-2");
    let h2 = w2_data.present_grant(&g2_bytes).expect("w-2 present g2");
    w2_data.act_under_grant(Some(h2));
    assert_eq!(w2_data.counter_get(counter_id, false).unwrap(), 10);
    assert_eq!(w2_data.counter_add(counter_id, 15, false).unwrap(), 25);

    // 3. Old grant g1 on w-1 is now fenced (FencingTokenStale) on both existing and fresh sessions.
    let stale_err = w1_data
        .counter_add(counter_id, 99, false)
        .expect_err("stale epoch 1 grant must be fenced");
    assert!(
        matches!(stale_err, DataError::FencingTokenStale(_)),
        "expected FencingTokenStale, got {stale_err:?}"
    );
    let mut w1_fresh = data.worker("w-1");
    let fresh_stale = w1_fresh
        .present_grant(&g1_bytes)
        .expect_err("re-presenting stale epoch 1 grant must fail");
    assert!(
        matches!(fresh_stale, DataError::FencingTokenStale(_)),
        "expected FencingTokenStale on re-present, got {fresh_stale:?}"
    );

    // 4. w-1 presenting w-2's fresh g2 is refused with Unauthorized (holder mismatch).
    let holder_err = w1_fresh
        .present_grant(&g2_bytes)
        .expect_err("w-1 presenting w-2's g2 must fail");
    assert!(
        matches!(holder_err, DataError::Unauthorized(_)),
        "expected Unauthorized for holder mismatch, got {holder_err:?}"
    );

    // Counter value remains untouched at 25.
    assert_eq!(data_api.counter_get(counter_id, false).unwrap(), 25);
}
