#![forbid(unsafe_code)]

//! Regional stateless L3/L4 edge router, cross-region hairpin relay (L10),
//! egress port-block allocator (T10), shared-IPv4 port-443 SNI TCP proxy tier (T7b),
//! and resumable exec/PTY control stream router (T7c).

pub mod api_client;
pub mod control_stream;
pub mod crypto;
pub mod packet;
pub mod port_blocks;
pub mod proxy_tier;
pub mod router;
pub mod service_domains;
pub mod service_router;
pub mod sni_proxy;
pub mod tunnel;

pub use crate::service_router::DEFAULT_SERVICE_AUTH_REQUIRED;

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch};

use crate::api_client::{ApiClientConfig, ServiceAuthFeed, ServiceAuthFeedConfig};
use crate::packet::build_ipv4_tcp_packet;
use crate::port_blocks::{
    BenchmarkProfile, Decision7BenchmarkReport, PoolConfig, PoolId, PortBlockAllocator,
    run_decision7_benchmark,
};
use crate::proxy_tier::{BalancingPolicy, HashKeySource, ServicePool};
use crate::router::{
    EdgeRouter, EdgeRouterConfig, EdgeUdpNode, FastRouteOutcome, InMemoryDirectory, LookupResult,
    SandboxLocation,
};
use crate::service_router::{ServiceAuthConfig, ServiceRouter, ServiceRouterConfig};
use crate::sni_proxy::{
    InMemorySniDirectory, ProxyV2Header, SniProxyConfig, SniProxyServer, SniTarget,
    build_tls_client_hello,
};

/// Measured hot-path throughput for the stateless L3/L4 edge router.
#[derive(Clone, Debug)]
pub struct RouterThroughputResult {
    pub packets: u64,
    pub packet_bytes: usize,
    pub elapsed: Duration,
    pub mpps: f64,
    pub gbps: f64,
    pub ns_per_packet: f64,
}

/// Measure hot-path stateless L3/L4 edge routing throughput (egress port-block return path)
/// using the zero-allocation [`EdgeRouter::route_internet_packet_fast`] path.
pub fn benchmark_router_throughput(packets: u64, payload_bytes: usize) -> RouterThroughputResult {
    let public_ip = Ipv4Addr::new(198, 51, 100, 10);
    let remote_ip = Ipv4Addr::new(203, 0, 113, 99);
    let sid = JobId::new(1, 42);

    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    dir.set_port_block(public_ip, 0, LookupResult::Found(sid));
    dir.set_location(
        sid,
        LookupResult::Found(SandboxLocation {
            job_id: sid,
            worker_id: 7,
            worker_addr: "127.0.0.1:40000".parse().unwrap(),
            epoch: PlacementEpoch(1),
            network_id: 100,
            region_id: 1,
        }),
    );

    let mut shared_ips = HashSet::new();
    shared_ips.insert(public_ip);
    let cfg = EdgeRouterConfig {
        local_region_id: 1,
        shared_egress_ips: shared_ips,
        ..EdgeRouterConfig::default()
    };
    let mut router = EdgeRouter::new(cfg, dir.clone(), dir.clone(), dir);

    let body = vec![0xab; payload_bytes];
    let pkt = build_ipv4_tcp_packet(remote_ip, public_ip, 443, 1024 + 5, 100, 200, 0x10, &body);
    let packet_bytes = pkt.len();
    let mut scratch = Vec::with_capacity(packet_bytes + 64);

    // Warm cache with 1 packet.
    let now = Instant::now();
    let warm = router.route_internet_packet_fast(&pkt, now, &mut scratch);
    assert!(matches!(warm, FastRouteOutcome::ForwardToWorker { .. }));

    let start = Instant::now();
    let mut routed = 0u64;
    for _ in 0..packets {
        let outcome = router.route_internet_packet_fast(&pkt, now, &mut scratch);
        if matches!(outcome, FastRouteOutcome::ForwardToWorker { .. }) {
            routed += 1;
        }
        std::hint::black_box(&scratch);
    }
    let elapsed = start.elapsed();
    assert_eq!(routed, packets);

    let secs = elapsed.as_secs_f64().max(1e-9);
    let mpps = (packets as f64) / secs / 1_000_000.0;
    let gbps = ((packets as f64) * (packet_bytes as f64) * 8.0) / secs / 1_000_000_000.0;
    let ns_per_packet = (elapsed.as_nanos() as f64) / (packets.max(1) as f64);

    RouterThroughputResult {
        packets,
        packet_bytes,
        elapsed,
        mpps,
        gbps,
        ns_per_packet,
    }
}

/// Measured overhead for the T7b Shared-IPv4 SNI TCP proxy tier over loopback sockets.
#[derive(Clone, Debug)]
pub struct SniProxyBenchResult {
    pub connections: usize,
    pub payload_bytes_per_conn: usize,
    pub elapsed: Duration,
    pub avg_conn_setup_and_splice_us: f64,
    pub p50_us: f64,
    pub p99_us: f64,
    pub aggregate_mbps: f64,
}

/// Measure real end-to-end TCP connection setup (PQ ClientHello SNI parse + PROXY v2 preamble)
/// and raw encrypted byte splicing overhead over `127.0.0.1:0`.
pub fn benchmark_sni_proxy_overhead(
    connections: usize,
    payload_bytes_per_conn: usize,
) -> Result<SniProxyBenchResult, String> {
    let backend_listener =
        TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind backend: {e}"))?;
    let backend_addr = backend_listener
        .local_addr()
        .map_err(|e| format!("backend local_addr: {e}"))?;

    let pq_hello = build_tls_client_hello("bench.rvisor.internal", 1800, 0);
    let hello_len = pq_hello.len();
    let expected_client_bytes = hello_len + payload_bytes_per_conn;

    let backend_thread = thread::spawn(move || {
        for _ in 0..connections {
            let Ok((mut stream, _)) = backend_listener.accept() else {
                break;
            };
            let _ = stream.set_nodelay(true);
            // Read PROXY v2 header (28 bytes for IPv4).
            let mut hdr_buf = [0u8; 28];
            if stream.read_exact(&mut hdr_buf).is_err() {
                break;
            }
            let Ok((_hdr, hdr_len)) = ProxyV2Header::decode(&hdr_buf) else {
                break;
            };
            debug_assert_eq!(hdr_len, 28);
            // Read ClientHello + encrypted payload.
            let mut body = vec![0u8; expected_client_bytes];
            if stream.read_exact(&mut body).is_err() {
                break;
            }
            // Reply with 64-byte encrypted ServerHello/ack.
            let _ = stream.write_all(&[0xeeu8; 64]);
        }
    });

    let dir = Arc::new(InMemorySniDirectory::default());
    dir.insert(
        "bench.rvisor.internal",
        SniTarget {
            job_id: JobId::new(1, 99),
            backend_addr,
            network_id: 1,
        },
    );

    let mut proxy = SniProxyServer::start(SniProxyConfig::default(), dir)
        .map_err(|e| format!("start sni proxy: {e}"))?;
    let proxy_addr = proxy.local_addr();

    let extra_payload = vec![0x55u8; payload_bytes_per_conn];
    let mut latencies_us = Vec::with_capacity(connections);
    let wall_start = Instant::now();

    for _ in 0..connections {
        let c_start = Instant::now();
        let mut client =
            TcpStream::connect(proxy_addr).map_err(|e| format!("connect proxy: {e}"))?;
        let _ = client.set_nodelay(true);
        client
            .write_all(&pq_hello)
            .map_err(|e| format!("write hello: {e}"))?;
        client
            .write_all(&extra_payload)
            .map_err(|e| format!("write payload: {e}"))?;
        let mut reply = [0u8; 64];
        client
            .read_exact(&mut reply)
            .map_err(|e| format!("read reply: {e}"))?;
        latencies_us.push(c_start.elapsed().as_nanos() as f64 / 1_000.0);
    }

    let elapsed = wall_start.elapsed();
    let _ = proxy.begin_drain(Duration::from_secs(2));
    let _ = backend_thread.join();

    latencies_us.sort_by(|a, b| a.total_cmp(b));
    let p50_us = latencies_us
        .get(latencies_us.len() / 2)
        .copied()
        .unwrap_or(0.0);
    let p99_idx = ((latencies_us.len() as f64) * 0.99).ceil() as usize;
    let p99_us = latencies_us
        .get(
            p99_idx
                .saturating_sub(1)
                .min(latencies_us.len().saturating_sub(1)),
        )
        .copied()
        .unwrap_or(0.0);
    let total_bytes = connections * (expected_client_bytes + 64);
    let avg_us = latencies_us.iter().sum::<f64>() / (latencies_us.len().max(1) as f64);
    let aggregate_mbps =
        ((total_bytes as f64) * 8.0) / elapsed.as_secs_f64().max(1e-9) / 1_000_000.0;

    Ok(SniProxyBenchResult {
        connections,
        payload_bytes_per_conn,
        elapsed,
        avg_conn_setup_and_splice_us: avg_us,
        p50_us,
        p99_us,
        aggregate_mbps,
    })
}

/// CLI entrypoint invoked by `src/main.rs` and reusable from tests.
pub fn run_cli(args: &[String]) -> Result<(), String> {
    let Some(cmd) = args.first().map(String::as_str) else {
        print_usage();
        return Ok(());
    };

    match cmd {
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(())
        }
        "bench-t10" => {
            let profile = if args.iter().any(|a| a == "--quick") {
                BenchmarkProfile::Quick
            } else {
                BenchmarkProfile::Full
            };
            let report: Decision7BenchmarkReport = run_decision7_benchmark(profile);
            println!("{}", report.to_markdown_table());
            Ok(())
        }
        "bench-router" => {
            let packets = parse_u64_flag(&args[1..], "--packets").unwrap_or(1_000_000);
            let payload_bytes = parse_u64_flag(&args[1..], "--payload").unwrap_or(1_200) as usize;
            let res = benchmark_router_throughput(packets, payload_bytes);
            println!(
                "router_throughput: packets={} pkt_bytes={} elapsed_ms={:.2} mpps={:.3} gbps={:.3} ns_per_pkt={:.1}",
                res.packets,
                res.packet_bytes,
                res.elapsed.as_secs_f64() * 1_000.0,
                res.mpps,
                res.gbps,
                res.ns_per_packet
            );
            Ok(())
        }
        "bench-sni" => {
            let conns = parse_u64_flag(&args[1..], "--connections").unwrap_or(200) as usize;
            let payload = parse_u64_flag(&args[1..], "--payload").unwrap_or(4096) as usize;
            let res = benchmark_sni_proxy_overhead(conns, payload)?;
            println!(
                "sni_proxy_bench: conns={} payload_bytes={} elapsed_ms={:.2} avg_us={:.1} p50_us={:.1} p99_us={:.1} mbps={:.2}",
                res.connections,
                res.payload_bytes_per_conn,
                res.elapsed.as_secs_f64() * 1_000.0,
                res.avg_conn_setup_and_splice_us,
                res.p50_us,
                res.p99_us,
                res.aggregate_mbps
            );
            Ok(())
        }
        "run" => run_edge_daemon(&args[1..]),
        "service-router" => run_service_router_cli(&args[1..]),
        other => Err(format!(
            "unknown subcommand `{other}` (run `rvisor-infra-edge --help`)"
        )),
    }
}

fn parse_u64_flag(args: &[String], flag: &str) -> Option<u64> {
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        if a == flag {
            return iter.next().and_then(|v| v.parse().ok());
        }
        if let Some(rest) = a.strip_prefix(&format!("{flag}=")) {
            return rest.parse().ok();
        }
    }
    None
}

fn parse_str_flag<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        if a == flag {
            return iter.next().map(String::as_str);
        }
        if let Some(rest) = a.strip_prefix(&format!("{flag}=")) {
            return Some(rest);
        }
    }
    None
}

fn run_edge_daemon(args: &[String]) -> Result<(), String> {
    let region_id = parse_u64_flag(args, "--region").unwrap_or(1) as u16;
    let internet_bind: SocketAddr = parse_str_flag(args, "--internet")
        .unwrap_or("127.0.0.1:0")
        .parse()
        .map_err(|e| format!("invalid --internet addr: {e}"))?;
    let tunnel_bind: SocketAddr = parse_str_flag(args, "--tunnel")
        .unwrap_or("127.0.0.1:0")
        .parse()
        .map_err(|e| format!("invalid --tunnel addr: {e}"))?;
    let inter_region_bind: SocketAddr = parse_str_flag(args, "--inter-region")
        .unwrap_or("127.0.0.1:0")
        .parse()
        .map_err(|e| format!("invalid --inter-region addr: {e}"))?;
    let sni_bind: SocketAddr = parse_str_flag(args, "--sni")
        .unwrap_or("127.0.0.1:0")
        .parse()
        .map_err(|e| format!("invalid --sni addr: {e}"))?;
    let run_ms = parse_u64_flag(args, "--run-ms");

    let mut allocator =
        PortBlockAllocator::new(PoolConfig::default()).map_err(|e| e.to_string())?;
    let shared_ip = Ipv4Addr::new(198, 51, 100, 1);
    allocator
        .register_address(PoolId::Shared, shared_ip, region_id)
        .map_err(|e| e.to_string())?;

    let mut shared_ips = HashSet::new();
    shared_ips.insert(shared_ip);
    let mut local_dedicated = HashSet::new();
    local_dedicated.insert(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 2)));

    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: region_id,
            shared_egress_ips: shared_ips,
            local_dedicated_ips: local_dedicated,
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        dir.clone(),
        dir,
    );

    let mut node = EdgeUdpNode::spawn(router, internet_bind, tunnel_bind, inter_region_bind, None)
        .map_err(|e| format!("spawn edge udp node: {e}"))?;

    let sni_dir = Arc::new(InMemorySniDirectory::default());
    let mut sni_proxy = SniProxyServer::start(
        SniProxyConfig {
            listen_addr: sni_bind,
            ..SniProxyConfig::default()
        },
        sni_dir,
    )
    .map_err(|e| format!("start sni proxy: {e}"))?;

    println!(
        "rvisor-infra-edge ready region={} internet={} tunnel={} inter_region={} sni={}",
        region_id,
        node.internet_addr(),
        node.tunnel_addr(),
        node.inter_region_addr(),
        sni_proxy.local_addr()
    );

    if let Some(ms) = run_ms {
        thread::sleep(Duration::from_millis(ms));
        let _ = sni_proxy.begin_drain(Duration::from_millis(500));
        node.shutdown();
    } else {
        loop {
            thread::sleep(Duration::from_secs(60));
        }
    }
    Ok(())
}

fn parse_all_str_flags<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let prefix = format!("{flag}=");
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        if a == flag {
            if let Some(v) = iter.next() {
                out.push(v.as_str());
            }
        } else if let Some(rest) = a.strip_prefix(&prefix) {
            out.push(rest);
        }
    }
    out
}

fn run_service_router_cli(args: &[String]) -> Result<(), String> {
    let listen_addr: SocketAddr = parse_str_flag(args, "--listen")
        .unwrap_or("127.0.0.1:0")
        .parse()
        .map_err(|e| format!("invalid --listen addr: {e}"))?;
    let service_id = parse_str_flag(args, "--service-id")
        .unwrap_or("default")
        .to_owned();
    let policy_str = parse_str_flag(args, "--policy").unwrap_or("least-in-flight");
    let drain_timeout_ms = parse_u64_flag(args, "--drain-timeout-ms").unwrap_or(30_000);
    let load_ttl_ms = parse_u64_flag(args, "--load-ttl-ms").unwrap_or(30_000);
    let load_bound_pct = parse_u64_flag(args, "--load-bound-pct").unwrap_or(125) as u32;
    let worker_threads = parse_u64_flag(args, "--worker-threads").unwrap_or(1) as usize;
    let expect_proxy_v2 = args.iter().any(|a| a == "--expect-proxy-v2");
    let upstream_h2 = args.iter().any(|a| a == "--upstream-h2");
    let run_ms = parse_u64_flag(args, "--run-ms");

    let policy = match policy_str {
        "round-robin" => BalancingPolicy::RoundRobin,
        "least-in-flight" => BalancingPolicy::LeastInFlight,
        "bounded-hash" => {
            let key_source = if let Some(hdr) = parse_str_flag(args, "--hash-header") {
                HashKeySource::Header(hdr.to_owned())
            } else if let Some(ck) = parse_str_flag(args, "--hash-cookie") {
                HashKeySource::Cookie(ck.to_owned())
            } else {
                HashKeySource::ClientAddr
            };
            BalancingPolicy::BoundedConsistentHash {
                key_source,
                load_bound_pct,
            }
        }
        "least-loaded" => BalancingPolicy::LeastLoadedReported {
            max_staleness_ms: load_ttl_ms,
        },
        other => {
            return Err(format!(
                "invalid --policy `{other}` (expected round-robin|least-in-flight|bounded-hash|least-loaded)"
            ));
        }
    };

    let backend_strs = parse_all_str_flags(args, "--backend");
    let mut backends = Vec::with_capacity(backend_strs.len());
    for raw in backend_strs {
        let addr: SocketAddr = raw
            .parse()
            .map_err(|e| format!("invalid --backend `{raw}`: {e}"))?;
        backends.push(addr);
    }

    let tenant_id = parse_u64_flag(args, "--tenant-id").unwrap_or(0);
    let known_hosts: Vec<String> = parse_all_str_flags(args, "--known-host")
        .into_iter()
        .map(str::to_owned)
        .collect();
    let tokens: Vec<Vec<u8>> = parse_all_str_flags(args, "--bearer-token")
        .into_iter()
        .map(|t| t.as_bytes().to_vec())
        .collect();
    let public = args.iter().any(|a| a == "--public");
    let api_addr = parse_str_flag(args, "--api")
        .map(|raw| {
            raw.parse::<SocketAddr>()
                .map_err(|e| format!("invalid --api addr: {e}"))
        })
        .transpose()?;
    if api_addr.is_some() && (public || !tokens.is_empty()) {
        return Err("--api takes auth from the API: drop --public and --bearer-token".to_owned());
    }
    if public && !tokens.is_empty() {
        return Err("--public and --bearer-token contradict each other: pick one".to_owned());
    }
    let auth_feed = match api_addr {
        Some(addr) => {
            let mut client = ApiClientConfig::new(addr);
            if let Some(tok) = parse_str_flag(args, "--api-token") {
                client = client.with_ingress_signer_token(tok);
            }
            let cfg = ServiceAuthFeedConfig::new(client, &service_id, tenant_id);
            Some(ServiceAuthFeed::start(cfg).map_err(|e| format!("start service-auth feed: {e}"))?)
        }
        None => None,
    };
    let auth = match &auth_feed {
        Some(feed) => feed.auth_config(),
        None if public => ServiceAuthConfig::Public,
        None => ServiceAuthConfig::default_for_service(tokens),
    };

    let pool = Arc::new(ServicePool::new(
        service_id.clone(),
        tenant_id,
        0,
        policy,
        false,
    ));
    for (idx, addr) in backends.iter().enumerate() {
        pool.add_replica(JobId::new(1, (idx as u64) + 1), *addr);
    }

    let drain_timeout = Duration::from_millis(drain_timeout_ms);
    let cfg = ServiceRouterConfig {
        service_id: service_id.clone(),
        tenant_id,
        listen_addr,
        worker_threads: worker_threads.max(1),
        tls: None,
        expect_proxy_v2,
        auth,
        drain_timeout,
        upstream_h2_prior_knowledge: upstream_h2,
        load_ttl: Duration::from_millis(load_ttl_ms),
        known_hosts,
        ..ServiceRouterConfig::default()
    };

    let mut router =
        ServiceRouter::start(cfg, pool).map_err(|e| format!("start service-router: {e}"))?;
    println!(
        "rvisor-infra-edge service-router ready service_id={} listen={} policy={} backends={}",
        service_id,
        router.local_addr(),
        policy_str,
        backends.len()
    );

    if let Some(ms) = run_ms {
        thread::sleep(Duration::from_millis(ms));
        let _ = router.drain_and_shutdown(drain_timeout);
    } else {
        loop {
            thread::sleep(Duration::from_secs(60));
        }
    }
    Ok(())
}

fn print_usage() {
    println!(
        "Usage: rvisor-infra-edge <command> [options]\n\n\
         Commands:\n\
         \x20 run [--region ID] [--internet ADDR] [--tunnel ADDR] [--inter-region ADDR] [--sni ADDR] [--run-ms MS]\n\
         \x20 service-router --listen ADDR --service-id ID --policy <round-robin|least-in-flight|bounded-hash|least-loaded> --backend ADDR [--backend ADDR ...] [--drain-timeout-ms MS] [--expect-proxy-v2] [--tenant-id N] [--known-host HOST ...] [--bearer-token TOK ... | --public | --api ADDR [--api-token TOK]] [--worker-threads N] [--run-ms MS]\n\
         \x20 bench-t10 [--full|--quick]              Run T10 Decision 7 port-block strategy benchmark\n\
         \x20 bench-router [--packets N] [--payload B] Measure stateless L3/L4 router throughput\n\
         \x20 bench-sni [--connections N] [--payload B] Measure SNI TCP proxy overhead\n\
         \x20 help                                    Show this usage message"
    );
}
