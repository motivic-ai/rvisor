//! The worker a placement names is looked up among the registrations of the job's shard.

#![forbid(unsafe_code)]

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

use rvisor_infra_api::{ApiBackend, ApiConfig, ApiServer};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, HostArch,
    JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, LeaderTerm, LeaseTerm, PlacementEpoch,
    PlacementRecord, PreemptionOutcome, RECORD_VERSION, WorkerId, pack_shard_id,
};

const TERM: LeaderTerm = LeaderTerm(1);

fn register(log: &SharedShardLog, worker_id: WorkerId, listen_addr: SocketAddr) {
    log.register_worker(WorkerSummary {
        worker_id,
        identity: format!("worker-{worker_id}"),
        listen_addr: listen_addr.to_string(),
        tunnel_addr: String::new(),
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

fn placed_job(log: &SharedShardLog, worker_id: WorkerId) -> JobId {
    let create = JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 0,
        tenant_id: 1,
        request_id: [1; 16],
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
    let job = log
        .append_create(Some(TERM), create, 1_700_000_000_000)
        .unwrap()
        .job_id;
    log.append_placement(
        TERM,
        PlacementRecord::assigned(job, worker_id, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
    )
    .unwrap();
    job
}

fn http(addr: SocketAddr, method: &str, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\n\
         Content-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let status = raw.split(' ').nth(1).unwrap().parse().unwrap();
    let body = raw.split_once("\r\n\r\n").map_or("", |(_, b)| b).to_owned();
    (status, body)
}

#[test]
fn a_departed_worker_is_not_replaced_by_another_shards_worker_with_its_number() {
    let near = pack_shard_id(3, 0).unwrap();
    let far = pack_shard_id(63, 0).unwrap();
    let near_log = SharedShardLog::new(ShardLog::in_memory(near, TERM));
    let far_log = SharedShardLog::new(ShardLog::in_memory(far, TERM));

    // Each shard's scheduler numbers its own workers, so both have a worker 1. Whatever the API
    // sends to the near shard's arrives at this listener.
    let near_worker = TcpListener::bind("127.0.0.1:0").unwrap();
    near_worker.set_nonblocking(true).unwrap();
    register(&near_log, 1, near_worker.local_addr().unwrap());
    let far_worker = TcpListener::bind("127.0.0.1:0").unwrap();
    register(&far_log, 1, far_worker.local_addr().unwrap());
    let job = placed_job(&far_log, 1);
    far_log.unregister_worker(1);

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedMultiShard(vec![(near, near_log), (far, far_log)]),
        )
        .with_worker_rpc_timeout(Duration::from_millis(500)),
    )
    .unwrap();

    for (method, action) in [("POST", "terminate"), ("GET", "output")] {
        let (status, body) = http(
            api.local_addr(),
            method,
            &format!("/v1/sandboxes/{job}/{action}"),
        );
        assert_eq!(status, 503, "{action}: {body}");
        assert!(body.contains("worker_not_found"), "{action}: {body}");
    }
    assert_eq!(
        near_worker.accept().map(drop).map_err(|e| e.kind()),
        Err(ErrorKind::WouldBlock),
        "nothing is sent to the other shard's worker 1"
    );
}
