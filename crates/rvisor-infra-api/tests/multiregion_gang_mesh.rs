//! Integration tests for Wave 3B D7:
//! - Multi-region fallback routing in `rvisor-infra-api` (`#2902`)
//! - WAL-persisted `/v1/job-groups` matching `rvisor_http.toml` (`#2901`)
//! - Durable tenant-scoped mesh IDs propagated to `SpawnItem` and `/v1/internal/locations/<job_id>` (`#1479`)

#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, MeshStore, RegionEndpointEntry, RegionFallbackRouter,
    TenantQuotaMode, TenantRecord, TenantRegistry,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_infra_membership::{RegionCapacitySnapshot, RegionState, RegionStatusEvent};
use rvisor_protocol::{
    Attempt, HostArch, JobId, LeaderTerm, LeaseTerm, MESH_ID_BIT, PlacementEpoch, PlacementKind,
    PlacementRecord, RECORD_VERSION,
};

const ADMIN: &str = "admin-d7-test-key";
const TERM: LeaderTerm = LeaderTerm(1);

fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");

    let payload = body.unwrap_or("");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
        payload.len()
    );
    if body.is_some() {
        req.push_str("Content-Type: application/json\r\n");
    }
    if let Some(tok) = bearer {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(payload);

    stream.write_all(req.as_bytes()).expect("write request");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read response");

    let (head, body_part) = raw.split_once("\r\n\r\n").expect("valid HTTP response");
    let status: u16 = head
        .lines()
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    (status, body_part.to_owned())
}

fn extract_json_string(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = body.find(&needle)? + needle.len();
    let end = body[start..].find('"')? + start;
    Some(body[start..end].to_owned())
}

fn extract_first_mesh_id(body: &str) -> Option<u64> {
    let needle = "\"mesh_ids\":[";
    let start = body.find(needle)? + needle.len();
    let rest = &body[start..];
    let end = rest.find(|c: char| !c.is_ascii_digit())?;
    rest[..end].parse::<u64>().ok()
}

#[test]
fn multiregion_fallback_fast_path_blackout_capacity_and_exhausted() {
    let router = Arc::new(
        RegionFallbackRouter::new(vec![
            RegionEndpointEntry {
                region_id: 1,
                region_name: "us-east-1".to_owned(),
                allow_sensitive_failover: true,
            },
            RegionEndpointEntry {
                region_id: 2,
                region_name: "us-west-2".to_owned(),
                allow_sensitive_failover: true,
            },
        ])
        .unwrap(),
    );

    let log = SharedShardLog::new(ShardLog::in_memory(0, TERM));
    let api = ApiServer::start(
        ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
            .with_api_key(Some(ADMIN.into()))
            .with_region_fallback_router(Arc::clone(&router)),
    )
    .unwrap();
    let addr = api.local_addr();

    // 1. Primary healthy fast path -> selects us-east-1.
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/sandboxes",
        Some(ADMIN),
        Some(r#"{"regions":["us-east-1","us-west-2"],"region_fallback":true}"#),
    );
    assert_eq!(status, 201, "body={body}");
    assert_eq!(
        extract_json_string(&body, "placed_region").as_deref(),
        Some("us-east-1")
    );

    // 2. Primary blacked out -> fails over to us-west-2.
    assert!(router.apply_region_event(&RegionStatusEvent {
        region_id: "us-east-1".to_owned(),
        previous_state: Some(RegionState::Healthy),
        state: RegionState::Blackout,
        epoch: 2,
        reason: "regional outage".to_owned(),
        updated_at_unix_ms: 2_000,
    }));
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/sandboxes",
        Some(ADMIN),
        Some(r#"{"regions":["us-east-1","us-west-2"],"region_fallback":true}"#),
    );
    assert_eq!(status, 201, "body={body}");
    assert_eq!(
        extract_json_string(&body, "placed_region").as_deref(),
        Some("us-west-2")
    );

    // 3. Primary recovers but is capacity-exhausted -> still fails over to us-west-2.
    assert!(router.apply_region_event(&RegionStatusEvent {
        region_id: "us-east-1".to_owned(),
        previous_state: Some(RegionState::Blackout),
        state: RegionState::Healthy,
        epoch: 3,
        reason: "recovered".to_owned(),
        updated_at_unix_ms: 3_000,
    }));
    assert!(router.update_region_capacity(RegionCapacitySnapshot {
        region_id: "us-east-1".to_owned(),
        state: RegionState::Healthy,
        epoch: 3,
        healthy_workers: 1,
        total_workers: 1,
        free_cpu_millis: 100,
        free_memory_mib: 64,
        on_demand_workers: 1,
        spot_workers: 0,
        gpus: Vec::new(),
        allow_sensitive: true,
        updated_at_unix_ms: 3_000,
    }));
    assert!(router.update_region_capacity(RegionCapacitySnapshot {
        region_id: "us-west-2".to_owned(),
        state: RegionState::Healthy,
        epoch: 1,
        healthy_workers: 4,
        total_workers: 4,
        free_cpu_millis: 8_000,
        free_memory_mib: 16_384,
        on_demand_workers: 4,
        spot_workers: 2,
        gpus: Vec::new(),
        allow_sensitive: true,
        updated_at_unix_ms: 3_000,
    }));
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/sandboxes",
        Some(ADMIN),
        Some(r#"{"regions":["us-east-1","us-west-2"],"region_fallback":true}"#),
    );
    assert_eq!(status, 201, "body={body}");
    assert_eq!(
        extract_json_string(&body, "placed_region").as_deref(),
        Some("us-west-2")
    );

    // 4. All regions unavailable -> HTTP 503 regions_unavailable.
    assert!(router.cordon_region("us-west-2"));
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/sandboxes",
        Some(ADMIN),
        Some(r#"{"regions":["us-east-1","us-west-2"],"region_fallback":true}"#),
    );
    assert_eq!(status, 503, "body={body}");
    assert!(body.contains("regions_unavailable"), "body={body}");
}

#[test]
fn job_groups_http_crud_and_wal_persistence_across_restart() {
    let dir = tempfile::TempDir::new().unwrap();

    let group_id = {
        let log = SharedShardLog::new(ShardLog::open(dir.path(), 0, TERM).unwrap());
        let api = ApiServer::start(
            ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
                .with_api_key(Some(ADMIN.into())),
        )
        .unwrap();
        let addr = api.local_addr();

        let (status, body) = http_request(
            addr,
            "POST",
            "/v1/job-groups",
            Some(ADMIN),
            Some(
                r#"{
                    "name": "train-cluster",
                    "image": "ubuntu:24.04",
                    "world_size": 2,
                    "placement": "gang",
                    "locality": "same_az",
                    "anti_affinity_host": true,
                    "fate_sharing": "terminate_group",
                    "master_port": 29500
                }"#,
            ),
        );
        assert_eq!(status, 201, "body={body}");
        assert!(body.contains("\"name\":\"train-cluster\""), "body={body}");
        assert!(body.contains("\"world_size\":2"), "body={body}");
        assert!(body.contains("\"placement\":\"gang\""), "body={body}");
        assert!(body.contains("\"locality\":\"same_az\""), "body={body}");
        assert!(body.contains("\"anti_affinity_host\":true"), "body={body}");
        assert!(
            body.contains("\"fate_sharing\":\"terminate_group\""),
            "body={body}"
        );
        assert!(
            body.contains("\"master_addr\":\"rank-0.train-cluster.mesh.rvisor.internal\""),
            "body={body}"
        );
        assert!(body.contains("\"alias\":\"rank-0\""), "body={body}");
        assert!(body.contains("\"alias\":\"rank-1\""), "body={body}");
        extract_json_string(&body, "id").expect("group id in response")
    };

    // Restart ShardLog + ApiServer from the same WAL directory.
    let log = SharedShardLog::new(ShardLog::open(dir.path(), 0, TERM).unwrap());
    let api = ApiServer::start(
        ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
            .with_api_key(Some(ADMIN.into())),
    )
    .unwrap();
    let addr = api.local_addr();

    let (status, body) = http_request(addr, "GET", "/v1/job-groups", Some(ADMIN), None);
    assert_eq!(status, 200, "body={body}");
    assert!(body.contains(&group_id), "body={body}");

    let (status, body) = http_request(
        addr,
        "GET",
        &format!("/v1/job-groups/{group_id}"),
        Some(ADMIN),
        None,
    );
    assert_eq!(status, 200, "body={body}");
    assert!(body.contains("\"name\":\"train-cluster\""), "body={body}");

    let (status, body) = http_request(
        addr,
        "DELETE",
        &format!("/v1/job-groups/{group_id}"),
        Some(ADMIN),
        None,
    );
    assert_eq!(status, 200, "body={body}");
    assert!(body.contains("\"deleted\":true"), "body={body}");

    let (status, _) = http_request(
        addr,
        "GET",
        &format!("/v1/job-groups/{group_id}"),
        Some(ADMIN),
        None,
    );
    assert_eq!(status, 404);
}

#[test]
fn durable_mesh_ids_tenant_isolation_spawn_propagation_and_locations() {
    let dir = tempfile::TempDir::new().unwrap();
    let mesh_path = dir.path().join("meshes.bin");
    let wal_dir = dir.path().join("wal");

    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(10, "t10", TenantQuotaMode::HomeShard))
        .unwrap();
    tenants
        .create_tenant(TenantRecord::new(20, "t20", TenantQuotaMode::HomeShard))
        .unwrap();
    let key10 = tenants.issue_api_key(10, "k10").unwrap().plaintext_key;
    let key20 = tenants.issue_api_key(20, "k20").unwrap().plaintext_key;

    let (mesh_id, job_id_str) = {
        let log = SharedShardLog::new(ShardLog::open(&wal_dir, 0, TERM).unwrap());
        let meshes = Arc::new(MeshStore::open(&mesh_path).unwrap());
        let api = ApiServer::start(
            ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
                .with_api_key(Some(ADMIN.into()))
                .with_tenants(tenants.clone())
                .with_mesh_store(meshes),
        )
        .unwrap();

        let (status, body) = http_request(
            api.local_addr(),
            "POST",
            "/v1/sandboxes",
            Some(&key10),
            Some(r#"{"meshes":["train-net"]}"#),
        );
        assert_eq!(status, 201, "body={body}");
        let mesh_id = extract_first_mesh_id(&body).expect("mesh_id in response");
        assert_ne!(mesh_id & MESH_ID_BIT, 0);
        let job_id_str = extract_json_string(&body, "job_id").expect("job_id in response");
        (mesh_id, job_id_str)
    };

    // Restart with reopened MeshStore + WAL.
    let log = SharedShardLog::new(ShardLog::open(&wal_dir, 0, TERM).unwrap());
    let meshes = Arc::new(MeshStore::open(&mesh_path).unwrap());
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_api_key(Some(ADMIN.into()))
        .with_tenants(tenants)
        .with_mesh_store(meshes),
    )
    .unwrap();

    // Tenant 20 cannot attach tenant 10's mesh_id.
    let (status, body) = http_request(
        api.local_addr(),
        "POST",
        "/v1/sandboxes",
        Some(&key20),
        Some(&format!(r#"{{"mesh_ids":[{mesh_id}]}}"#)),
    );
    assert_eq!(status, 403, "body={body}");
    assert!(body.contains("mesh_forbidden"), "body={body}");

    // Verify SpawnItem propagation and /v1/internal/locations/<job_id> listing.
    let job_id: JobId = job_id_str.parse().expect("parse job_id");
    let queried = log.query_job(job_id);
    let create_req = queried.create_request.expect("persisted create_request");
    assert_eq!(create_req.mesh_ids[0], mesh_id);

    let spawn_item = rvisor_infra_scheduler::build_spawn_item(
        job_id,
        &create_req,
        Attempt(1),
        PlacementEpoch(1),
    )
    .expect("build_spawn_item");
    assert_eq!(spawn_item.mesh_ids[0], mesh_id);

    // Place job on a registered worker and query /internal/v1/locations/<job_id>.
    log.register_worker(WorkerSummary {
        worker_id: 7,
        identity: "w7".to_owned(),
        listen_addr: "127.0.0.1:9001".to_owned(),
        tunnel_addr: "127.0.0.1:9101".to_owned(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(1),
        total_cpu_millis: 4000,
        free_cpu_millis: 4000,
        total_memory_mib: 8192,
        free_memory_mib: 8192,
        reclaimable: false,
        draining: false,
        active_jobs: 0,
        spiffe_uri: String::new(),
    });
    log.append_placement(
        TERM,
        PlacementRecord {
            record_version: RECORD_VERSION,
            kind: PlacementKind::Assigned,
            job_id,
            worker_id: 7,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            network_id: job_id.private_network_id().unwrap(),
            egress_block: 0,
            placed_at_unix_ms: 1_000,
        },
    )
    .unwrap();

    let (status, body) = http_request(
        api.internal_addr(),
        "GET",
        &format!("/internal/v1/locations/{job_id}"),
        Some(ADMIN),
        None,
    );
    assert_eq!(status, 200, "body={body}");
    assert_eq!(extract_first_mesh_id(&body), Some(mesh_id));
}
