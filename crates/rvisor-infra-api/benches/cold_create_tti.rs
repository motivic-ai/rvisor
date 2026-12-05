//! Wave 3B D7 Cold Sandbox Create TTI Overhead Benchmark (`#3119`, `#2901`, `#2902`, `#1479`).
//!
//! Measures in the same run against a live loopback `ApiServer` + embedded `ShardLog`:
//!   a) Baseline single-region cold sandbox create TTI (`POST /v1/sandboxes` -> log commit -> 201).
//!   b) Cold sandbox create TTI with `RegionFallbackRouter` enabled (primary healthy fast-path
//!      AND primary-blackout failover path), bounded TLV `PlacementSpec` encode/decode, and
//!      durable `MeshStore` resolution.
//!   c) Prints exact p50 / p95 / p99 / mean microsecond timings and exact delta (`+us`, `+%`)
//!      against baseline.

#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, MeshStore, RegionEndpointEntry, RegionFallbackRouter,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_infra_membership::{RegionState, RegionStatusEvent};
use rvisor_protocol::{GpuAffinitySpec, GpuInterconnectTier, LeaderTerm, PlacementSpec};

const WARMUP_ITERS: usize = 100;
const BENCH_ITERS: usize = 1_000;
const ADMIN_KEY: &str = "bench-d7-tti-key";

struct LatencySummary {
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
    mean_us: f64,
}

fn summarize(samples_ns: &mut [u64]) -> LatencySummary {
    samples_ns.sort_unstable();
    let n = samples_ns.len();
    let pct = |p: f64| -> f64 {
        let idx = ((n as f64 - 1.0) * p).round() as usize;
        samples_ns[idx.min(n - 1)] as f64 / 1_000.0
    };
    let sum: u128 = samples_ns.iter().map(|&v| u128::from(v)).sum();
    LatencySummary {
        p50_us: pct(0.50),
        p95_us: pct(0.95),
        p99_us: pct(0.99),
        mean_us: (sum as f64 / n as f64) / 1_000.0,
    }
}

struct KeepAliveClient {
    reader: BufReader<TcpStream>,
}

impl KeepAliveClient {
    fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
        stream.set_nodelay(true).expect("nodelay");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("write timeout");
        Self {
            reader: BufReader::new(stream),
        }
    }

    fn post_sandbox(&mut self, body: &[u8]) -> u16 {
        let header = format!(
            "POST /v1/sandboxes HTTP/1.1\r\n\
             Host: localhost\r\n\
             Authorization: Bearer {ADMIN_KEY}\r\n\
             Content-Type: application/json\r\n\
             Connection: keep-alive\r\n\
             Content-Length: {}\r\n\r\n",
            body.len()
        );
        let stream = self.reader.get_mut();
        stream.write_all(header.as_bytes()).expect("write header");
        stream.write_all(body).expect("write body");
        stream.flush().expect("flush");

        let mut status_line = String::new();
        self.reader
            .read_line(&mut status_line)
            .expect("read status line");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("numeric status");

        let mut content_len: usize = 0;
        loop {
            let mut line = String::new();
            self.reader.read_line(&mut line).expect("read header line");
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                content_len = v.trim().parse().expect("content-length");
            }
        }
        let mut resp_body = vec![0u8; content_len];
        self.reader
            .read_exact(&mut resp_body)
            .expect("read response body");
        status
    }
}

fn run_http_case(addr: SocketAddr, body: &[u8]) -> LatencySummary {
    let mut client = KeepAliveClient::connect(addr);
    for _ in 0..WARMUP_ITERS {
        assert_eq!(client.post_sandbox(body), 201);
    }
    let mut samples = Vec::with_capacity(BENCH_ITERS);
    for _ in 0..BENCH_ITERS {
        let start = Instant::now();
        let status = client.post_sandbox(body);
        let elapsed_ns = start.elapsed().as_nanos() as u64;
        assert_eq!(status, 201);
        samples.push(elapsed_ns);
    }
    summarize(&mut samples)
}

fn bench_placement_spec_tlv() -> LatencySummary {
    let spec = PlacementSpec {
        gang_group_id: Some(0x1234_5678_9abc_def0),
        gang_rank: Some(0),
        gang_world_size: Some(8),
        gpu_affinity: Some(GpuAffinitySpec {
            min_interconnect: GpuInterconnectTier::NvSwitch,
            require_same_az: true,
            require_same_nvlink_fabric: false,
            require_single_nvlink_island: true,
            min_nvlink_links_per_gpu: 12,
        }),
        fallback_regions: vec!["us-east-1".to_owned(), "us-west-2".to_owned()],
        region_fallback: true,
        exact_gpu_class: Some("h100-sxm5-80gb".to_owned()),
        vivid_cpu_tag: None,
        vivid_machine_view_digest: None,
    };
    let mut buf = Vec::with_capacity(256);
    for _ in 0..WARMUP_ITERS {
        buf.clear();
        spec.encode_into(&mut buf).unwrap();
        let decoded = PlacementSpec::decode(&buf).unwrap();
        assert_eq!(decoded.gang_group_id, spec.gang_group_id);
    }
    let mut samples = Vec::with_capacity(BENCH_ITERS);
    for _ in 0..BENCH_ITERS {
        let start = Instant::now();
        buf.clear();
        spec.encode_into(&mut buf).unwrap();
        let decoded = PlacementSpec::decode(&buf).unwrap();
        let elapsed_ns = start.elapsed().as_nanos() as u64;
        assert_eq!(decoded.gang_world_size, Some(8));
        samples.push(elapsed_ns);
    }
    summarize(&mut samples)
}

fn print_row(label: &str, s: &LatencySummary, base_p50_us: Option<f64>) {
    match base_p50_us {
        None => {
            println!(
                "{label:<46} p50={:>7.2} us  p95={:>7.2} us  p99={:>7.2} us  mean={:>7.2} us  (baseline)",
                s.p50_us, s.p95_us, s.p99_us, s.mean_us
            );
        }
        Some(base) => {
            let delta_us = s.p50_us - base;
            let delta_pct = if base > 0.0 {
                (delta_us / base) * 100.0
            } else {
                0.0
            };
            println!(
                "{label:<46} p50={:>7.2} us  p95={:>7.2} us  p99={:>7.2} us  mean={:>7.2} us  delta={:+6.2} us ({:+5.2}%)",
                s.p50_us, s.p95_us, s.p99_us, s.mean_us, delta_us, delta_pct
            );
        }
    }
}

fn main() {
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
    let meshes = Arc::new(MeshStore::in_memory());
    let _ = meshes.create_or_get(1, "bench-mesh", 1_000).unwrap();

    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api = ApiServer::start(
        ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
            .with_api_key(Some(ADMIN_KEY.into()))
            .with_region_fallback_router(Arc::clone(&router))
            .with_mesh_store(meshes),
    )
    .unwrap();
    let addr = api.local_addr();

    println!(
        "D7 Cold Sandbox Create TTI Overhead Benchmark (warmup={WARMUP_ITERS}, iters={BENCH_ITERS})"
    );
    println!("{}", "-".repeat(120));

    // a) Baseline single-region cold sandbox create (no fallback regions, no meshes).
    let baseline = run_http_case(addr, br#"{}"#);
    print_row("baseline single-region cold create", &baseline, None);

    // b1) Multi-region fallback enabled: primary healthy fast-path.
    let primary_fast = run_http_case(
        addr,
        br#"{"regions":["us-east-1","us-west-2"],"region_fallback":true}"#,
    );
    print_row(
        "multiregion fallback (primary healthy)",
        &primary_fast,
        Some(baseline.p50_us),
    );

    // b2) Multi-region fallback enabled: primary blacked out -> secondary failover.
    assert!(router.apply_region_event(&RegionStatusEvent {
        region_id: "us-east-1".to_owned(),
        previous_state: Some(RegionState::Healthy),
        state: RegionState::Blackout,
        epoch: 2,
        reason: "bench blackout".to_owned(),
        updated_at_unix_ms: 2_000,
    }));
    let failover = run_http_case(
        addr,
        br#"{"regions":["us-east-1","us-west-2"],"region_fallback":true}"#,
    );
    print_row(
        "multiregion fallback (primary blackout)",
        &failover,
        Some(baseline.p50_us),
    );

    // b3) Durable mesh ID resolution on cold create.
    let with_mesh = run_http_case(addr, br#"{"meshes":["bench-mesh"]}"#);
    print_row(
        "cold create + durable mesh resolution",
        &with_mesh,
        Some(baseline.p50_us),
    );

    // b4) Bounded TLV PlacementSpec encode + decode micro-benchmark.
    let tlv = bench_placement_spec_tlv();
    print_row("PlacementSpec TLV encode+decode (in-proc)", &tlv, None);
}
