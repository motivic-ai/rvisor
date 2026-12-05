#![forbid(unsafe_code)]

//! Hermetic HTTP integration tests for `JobGroup` gang scheduling (`#2901`) and
//! multi-region placement fallback (`#2902`) in `rvisor-sdk`.

mod common;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use common::parse_json;
use rvisor_sdk::{
    Client, CreateJobGroupRequest, CreateSandboxRequest, DEFAULT_GROUP_MASTER_PORT, Error,
    GpuAffinitySpec, GpuInterconnectTier, GpuRequirement, GroupFateSharing, GroupLocality,
    GroupPlacementMode, JobId, JobTier, group_master_addr, group_rendezvous_env,
};

#[derive(Clone, Debug)]
struct CapturedReq {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: String,
}

type Handler = Arc<dyn Fn(&CapturedReq) -> (u16, &'static str, String) + Send + Sync + 'static>;

struct MockServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    captured: Arc<Mutex<Vec<CapturedReq>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&CapturedReq) -> (u16, &'static str, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let captured = Arc::new(Mutex::new(Vec::new()));
        let cap_bg = Arc::clone(&captured);
        let handler: Handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = incoming else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let target = parts.next().unwrap_or("").to_owned();
                let mut headers = BTreeMap::new();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        let key = k.trim().to_ascii_lowercase();
                        let val = v.trim().to_owned();
                        if key == "content-length" {
                            content_len = val.parse().unwrap_or(0);
                        }
                        headers.insert(key, val);
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let req = CapturedReq {
                    method,
                    target,
                    headers,
                    body: String::from_utf8_lossy(&body).into_owned(),
                };
                cap_bg.lock().unwrap().push(req.clone());
                let (status, reason, resp_body) = handler(&req);
                let raw = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(raw.as_bytes());
            }
        });

        Self {
            addr,
            stop,
            captured,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn captured(&self) -> Vec<CapturedReq> {
        self.captured.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn sample_group_json(group_id: &str) -> String {
    format!(
        r#"{{
            "id": "{group_id}",
            "name": "train-8x-h100",
            "state": "running",
            "world_size": 2,
            "placement": "gang",
            "locality": "same_az",
            "anti_affinity_host": true,
            "fate_sharing": "terminate_group",
            "gpu_affinity": {{
                "min_interconnect": "nvlink",
                "require_same_az": true,
                "require_same_nvlink_fabric": false,
                "require_single_nvlink_island": true,
                "min_nvlink_links_per_gpu": 4
            }},
            "master_addr": "rank-0.train-8x-h100.mesh.rvisor.internal",
            "master_port": 29500,
            "placed_region": "us-west-2",
            "members": [
                {{
                    "rank": 0,
                    "job_id": "job-0000000000000001",
                    "alias": "rank-0",
                    "state": "running",
                    "worker_id": "worker-0000000000001",
                    "region": "us-west-2"
                }},
                {{
                    "rank": 1,
                    "job_id": "job-0000000000000002",
                    "alias": "rank-1",
                    "state": "running",
                    "worker_id": "worker-0000000000002",
                    "region": "us-west-2"
                }}
            ],
            "created_unix_ms": 1700000000000,
            "updated_unix_ms": 1700000000500
        }}"#
    )
}

#[test]
fn job_group_crud_roundtrip_over_http() {
    let group_id = "group-00000000000000000001";
    let server = MockServer::start(
        move |req| match (req.method.as_str(), req.target.as_str()) {
            ("POST", "/v1/job-groups") => (201, "Created", sample_group_json(group_id)),
            ("GET", "/v1/job-groups/group-00000000000000000001") => {
                (200, "OK", sample_group_json(group_id))
            }
            ("GET", "/v1/job-groups?limit=10&cursor=cur1") => (
                200,
                "OK",
                format!(
                    r#"{{"items":[{}],"next_cursor":"cur2"}}"#,
                    sample_group_json(group_id)
                ),
            ),
            ("DELETE", "/v1/job-groups/group-00000000000000000001") => (
                200,
                "OK",
                format!(r#"{{"deleted":true,"id":"{group_id}"}}"#),
            ),
            _ => (404, "Not Found", r#"{"error":"not_found"}"#.to_owned()),
        },
    );

    let client = Client::connect(server.base_url()).unwrap();
    let sandbox = CreateSandboxRequest::new()
        .with_image("pytorch:2.5")
        .with_tier(JobTier::OnDemand)
        .with_gpu(GpuRequirement {
            kind: "h100".to_owned(),
            count: 4,
        })
        .with_regions(["us-east-1", "us-west-2"])
        .with_region_fallback(true);
    let create_req = CreateJobGroupRequest::new("train-8x-h100", 2, sandbox)
        .with_placement(GroupPlacementMode::Gang)
        .with_locality(GroupLocality::SameAz)
        .with_anti_affinity_host(true)
        .with_fate_sharing(GroupFateSharing::TerminateGroup)
        .with_gpu_affinity(GpuAffinitySpec {
            min_interconnect: GpuInterconnectTier::NvLink,
            require_same_az: true,
            require_same_nvlink_fabric: false,
            require_single_nvlink_island: true,
            min_nvlink_links_per_gpu: 4,
        })
        .with_request_id([0xAB; 16]);

    let created = client.create_job_group(&create_req).unwrap();
    assert_eq!(created.id, group_id);
    assert_eq!(created.world_size, 2);
    assert_eq!(created.placement, GroupPlacementMode::Gang);
    assert_eq!(created.locality, GroupLocality::SameAz);
    assert!(created.anti_affinity_host);
    assert_eq!(created.fate_sharing, GroupFateSharing::TerminateGroup);
    assert_eq!(created.master_addr, group_master_addr("train-8x-h100"));
    assert_eq!(created.master_port, DEFAULT_GROUP_MASTER_PORT);
    assert_eq!(created.placed_region.as_deref(), Some("us-west-2"));
    assert_eq!(created.members.len(), 2);
    assert_eq!(
        created.members[0].job_id,
        "job-0000000000000001".parse::<JobId>().unwrap()
    );
    assert_eq!(created.members[1].alias, "rank-1");
    assert_eq!(created.updated_unix_ms, 1_700_000_000_500);

    let env = group_rendezvous_env(group_id, "train-8x-h100", 1, 2, DEFAULT_GROUP_MASTER_PORT);
    assert_eq!(
        env,
        vec![
            ("RVISOR_GROUP_ID".to_owned(), group_id.to_owned()),
            ("RVISOR_RANK".to_owned(), "1".to_owned()),
            ("RVISOR_WORLD_SIZE".to_owned(), "2".to_owned()),
            (
                "RVISOR_MASTER_ADDR".to_owned(),
                "rank-0.train-8x-h100.mesh.rvisor.internal".to_owned()
            ),
            ("RVISOR_MASTER_PORT".to_owned(), "29500".to_owned()),
        ]
    );

    let fetched = client.get_job_group(group_id).unwrap();
    assert_eq!(fetched, created);

    let listed = client.list_job_groups(Some(10), Some("cur1")).unwrap();
    assert_eq!(listed.items.len(), 1);
    assert_eq!(listed.next_cursor.as_deref(), Some("cur2"));

    let deleted = client.delete_job_group(group_id).unwrap();
    assert!(deleted.deleted);
    assert_eq!(deleted.id, group_id);

    let reqs = server.captured();
    assert_eq!(reqs.len(), 4);
    assert_eq!(
        reqs[0].headers.get("idempotency-key").map(String::as_str),
        Some("abababababababababababababababab")
    );
    let body = parse_json(&reqs[0].body).unwrap();
    assert!(body.get("sandbox").is_none());
    assert_eq!(
        body.get("name").and_then(|v| v.as_str()),
        Some("train-8x-h100")
    );
    assert_eq!(
        body.get("image").and_then(|v| v.as_str()),
        Some("pytorch:2.5")
    );
    assert_eq!(body.get("world_size").and_then(|v| v.as_u64()), Some(2));
    assert_eq!(body.get("placement").and_then(|v| v.as_str()), Some("gang"));
    assert_eq!(
        body.get("locality").and_then(|v| v.as_str()),
        Some("same_az")
    );
    assert_eq!(
        body.get("anti_affinity_host").and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        body.get("gpu_affinity")
            .and_then(|v| v.get("min_interconnect"))
            .and_then(|v| v.as_str()),
        Some("nvlink")
    );
    assert_eq!(
        body.get("region_fallback").and_then(|v| v.as_bool()),
        Some(true)
    );
    let regions = body.get("regions").and_then(|v| v.as_array()).unwrap();
    assert_eq!(regions.len(), 2);
    assert_eq!(regions[0].as_str(), Some("us-east-1"));
    assert_eq!(regions[1].as_str(), Some("us-west-2"));
}

#[test]
fn client_side_validation_rejects_bad_group_and_region_inputs() {
    let server = MockServer::start(|_| (500, "Error", "{}".to_owned()));
    let client = Client::connect(server.base_url()).unwrap();

    // same_host + anti_affinity_host conflict.
    let bad_group = CreateJobGroupRequest::new("g", 2, CreateSandboxRequest::new())
        .with_locality(GroupLocality::SameHost)
        .with_anti_affinity_host(true);
    assert!(matches!(
        client.create_job_group(&bad_group),
        Err(Error::InvalidInput(_))
    ));

    // Invalid group_id on get/delete.
    assert!(matches!(
        client.get_job_group("job-0000000000000001"),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.delete_job_group("not-a-group"),
        Err(Error::InvalidInput(_))
    ));

    // Duplicate regions rejected.
    let dup_regions = CreateSandboxRequest::new()
        .with_image("alpine")
        .with_regions(["us-east-1", "us-east-1"]);
    assert!(matches!(
        client.create_sandbox(&dup_regions),
        Err(Error::InvalidInput(_))
    ));

    // Too many regions (> 16) rejected.
    let many: Vec<String> = (0..17).map(|i| format!("region-{i}")).collect();
    let too_many = CreateSandboxRequest::new()
        .with_image("alpine")
        .with_regions(many);
    assert!(matches!(
        client.create_sandbox(&too_many),
        Err(Error::InvalidInput(_))
    ));

    // Whitespace in region rejected.
    let ws_region = CreateSandboxRequest::new()
        .with_image("alpine")
        .with_regions(["us-east-1 "]);
    assert!(matches!(
        client.create_sandbox(&ws_region),
        Err(Error::InvalidInput(_))
    ));

    // No network requests should have been sent for any invalid input.
    assert!(server.captured().is_empty());
}

#[test]
fn create_sandbox_multi_region_fallback_parses_placed_region() {
    let server = MockServer::start(|req| {
        assert_eq!(req.method, "POST");
        assert_eq!(req.target, "/v1/sandboxes");
        (
            201,
            "Created",
            r#"{
                "job_id": "job-0000000000000009",
                "state": "running",
                "region": "us-east-1",
                "placed_region": "us-west-2",
                "tier": "on-demand"
            }"#
            .to_owned(),
        )
    });

    let client = Client::connect(server.base_url()).unwrap();
    let req = CreateSandboxRequest::new()
        .with_image("alpine:3.20")
        .with_regions(["us-east-1", "us-west-2", "eu-central-1"])
        .with_region_fallback(true);
    let info = client.create_sandbox(&req).unwrap();
    assert_eq!(info.region.as_deref(), Some("us-east-1"));
    assert_eq!(info.placed_region.as_deref(), Some("us-west-2"));

    let captured = server.captured();
    assert_eq!(captured.len(), 1);
    let body = parse_json(&captured[0].body).unwrap();
    let regions: Vec<&str> = body
        .get("regions")
        .and_then(|v| v.as_array())
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(regions, vec!["us-east-1", "us-west-2", "eu-central-1"]);
    assert_eq!(
        body.get("region_fallback").and_then(|v| v.as_bool()),
        Some(true)
    );
}
