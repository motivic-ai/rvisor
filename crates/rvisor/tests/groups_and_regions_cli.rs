#![forbid(unsafe_code)]

//! Hermetic CLI integration tests for `rvisor group` (`#2901`) and
//! `rvisor sandbox create --regions ... --region-fallback` (`#2902`).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor::json::{JsonValue, parse_json};

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

#[derive(Clone, Debug)]
struct CapturedReq {
    method: String,
    target: String,
    body: String,
}

type Handler = Arc<dyn Fn(&CapturedReq) -> (u16, &'static str, String) + Send + Sync + 'static>;

struct MockApi {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    captured: Arc<Mutex<Vec<CapturedReq>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockApi {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&CapturedReq) -> (u16, &'static str, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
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
                    if let Some((k, v)) = trimmed.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let req = CapturedReq {
                    method,
                    target,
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

impl Drop for MockApi {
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
                "require_same_az": false,
                "require_same_nvlink_fabric": false,
                "require_single_nvlink_island": false,
                "min_nvlink_links_per_gpu": 0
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
                }}
            ],
            "created_unix_ms": 1700000000000,
            "updated_unix_ms": 1700000000500
        }}"#
    )
}

#[test]
fn cli_group_create_get_ls_delete_roundtrip() {
    let group_id = "group-00000000000000000001";
    let api = MockApi::start(
        move |req| match (req.method.as_str(), req.target.as_str()) {
            ("POST", "/v1/job-groups") => (201, "Created", sample_group_json(group_id)),
            ("GET", "/v1/job-groups/group-00000000000000000001") => {
                (200, "OK", sample_group_json(group_id))
            }
            ("GET", "/v1/job-groups?limit=5") => (
                200,
                "OK",
                format!(r#"{{"items":[{}]}}"#, sample_group_json(group_id)),
            ),
            ("DELETE", "/v1/job-groups/group-00000000000000000001") => (
                200,
                "OK",
                format!(r#"{{"deleted":true,"id":"{group_id}"}}"#),
            ),
            _ => (404, "Not Found", r#"{"error":"not_found"}"#.to_owned()),
        },
    );

    // 1. create (--json)
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &api.base_url(),
            "--json",
            "group",
            "create",
            "train-8x-h100",
            "--world-size",
            "2",
            "--image",
            "pytorch:2.5",
            "--placement",
            "gang",
            "--locality",
            "same_az",
            "--anti-affinity-host",
            "--fate-sharing",
            "terminate_group",
            "--gpu",
            "h100:4",
            "--gpu-interconnect",
            "nvlink",
            "--regions",
            "us-east-1,us-west-2",
            "--region-fallback",
        ])
        .output()
        .expect("run group create");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val = parse_json(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
    assert_eq!(val.get("id").and_then(JsonValue::as_str), Some(group_id));
    assert_eq!(
        val.get("placed_region").and_then(JsonValue::as_str),
        Some("us-west-2")
    );

    // 2. get (human)
    let out = Command::new(rvisor_bin())
        .args(["--url", &api.base_url(), "group", "get", group_id])
        .output()
        .expect("run group get");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(&format!("id: {group_id}")));
    assert!(stdout.contains("placed_region: us-west-2"));

    // 3. ls (--limit 5 --json)
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &api.base_url(),
            "--json",
            "group",
            "ls",
            "--limit",
            "5",
        ])
        .output()
        .expect("run group ls");
    assert!(out.status.success());
    let val = parse_json(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
    assert_eq!(
        val.get("items")
            .and_then(JsonValue::as_array)
            .map(<[JsonValue]>::len),
        Some(1)
    );

    // 4. delete (--json)
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &api.base_url(),
            "--json",
            "group",
            "delete",
            group_id,
        ])
        .output()
        .expect("run group delete");
    assert!(out.status.success());
    let val = parse_json(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
    assert_eq!(val.get("deleted").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(val.get("id").and_then(JsonValue::as_str), Some(group_id));

    let reqs = api.captured();
    assert_eq!(reqs.len(), 4);
    let create_body = parse_json(&reqs[0].body).unwrap();
    assert!(create_body.get("sandbox").is_none());
    assert_eq!(
        create_body.get("name").and_then(JsonValue::as_str),
        Some("train-8x-h100")
    );
    assert_eq!(
        create_body.get("image").and_then(JsonValue::as_str),
        Some("pytorch:2.5")
    );
    assert_eq!(
        create_body
            .get("region_fallback")
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    let create_regions: Vec<&str> = create_body
        .get("regions")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .filter_map(JsonValue::as_str)
        .collect();
    assert_eq!(create_regions, vec!["us-east-1", "us-west-2"]);
}

#[test]
fn cli_sandbox_create_regions_and_fallback() {
    let api = MockApi::start(|req| {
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

    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &api.base_url(),
            "sandbox",
            "create",
            "--image",
            "alpine:3.20",
            "--regions",
            "us-east-1,us-west-2",
            "--region-fallback",
        ])
        .output()
        .expect("run sandbox create");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("placed_region: us-west-2"));

    let reqs = api.captured();
    assert_eq!(reqs.len(), 1);
    let body = parse_json(&reqs[0].body).unwrap();
    assert_eq!(
        body.get("region_fallback").and_then(JsonValue::as_bool),
        Some(true)
    );
    let regions: Vec<&str> = body
        .get("regions")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .filter_map(JsonValue::as_str)
        .collect();
    assert_eq!(regions, vec!["us-east-1", "us-west-2"]);
}
