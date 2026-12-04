#![forbid(unsafe_code)]

//! Hot-path stateless L3/L4 edge router throughput and shared-IPv4 SNI TCP proxy
//! overhead benchmarks.
//!
//! Run with:
//! `cargo bench -p rvisor-infra-edge --bench router_sni_bench -- [--packets N] [--payload B] [--connections N] [--sni-payload B]`

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_edge::packet::build_ipv4_tcp_packet;
use rvisor_infra_edge::router::{
    EdgeRouter, EdgeRouterConfig, FastRouteOutcome, InMemoryDirectory, LookupResult,
    SandboxLocation,
};
use rvisor_infra_edge::sni_proxy::{
    InMemorySniDirectory, ProxyV2Header, SniProxyConfig, SniProxyServer, SniTarget,
    build_tls_client_hello,
};
use rvisor_protocol::{JobId, PlacementEpoch};

#[derive(Clone, Debug)]
struct RouterThroughputResult {
    packets: u64,
    packet_bytes: usize,
    elapsed: Duration,
    mpps: f64,
    gbps: f64,
    ns_per_packet: f64,
}

fn benchmark_router_throughput(packets: u64, payload_bytes: usize) -> RouterThroughputResult {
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

#[derive(Clone, Debug)]
struct SniProxyBenchResult {
    connections: usize,
    payload_bytes_per_conn: usize,
    elapsed: Duration,
    avg_conn_setup_and_splice_us: f64,
    p50_us: f64,
    p99_us: f64,
    aggregate_mbps: f64,
}

fn benchmark_sni_proxy_overhead(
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
            let mut hdr_buf = [0u8; 28];
            if stream.read_exact(&mut hdr_buf).is_err() {
                break;
            }
            let Ok((_hdr, hdr_len)) = ProxyV2Header::decode(&hdr_buf) else {
                break;
            };
            debug_assert_eq!(hdr_len, 28);
            let mut body = vec![0u8; expected_client_bytes];
            if stream.read_exact(&mut body).is_err() {
                break;
            }
            let _ = stream.write_all(&[0xeeu8; 64]);
        }
    });

    let dir = Arc::new(InMemorySniDirectory::default());
    dir.insert(
        "bench.rvisor.internal",
        SniTarget {
            job_id: JobId::new(1, 99),
            backend_addr,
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

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let packets = parse_u64_flag(&args, "--packets").unwrap_or(1_000_000);
    let payload_bytes = parse_u64_flag(&args, "--payload").unwrap_or(1_200) as usize;
    let conns = parse_u64_flag(&args, "--connections").unwrap_or(200) as usize;
    let sni_payload = parse_u64_flag(&args, "--sni-payload").unwrap_or(4096) as usize;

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

    let sni = benchmark_sni_proxy_overhead(conns, sni_payload).expect("sni bench");
    println!(
        "sni_proxy_bench: conns={} payload_bytes={} elapsed_ms={:.2} avg_us={:.1} p50_us={:.1} p99_us={:.1} mbps={:.2}",
        sni.connections,
        sni.payload_bytes_per_conn,
        sni.elapsed.as_secs_f64() * 1_000.0,
        sni.avg_conn_setup_and_splice_us,
        sni.p50_us,
        sni.p99_us,
        sni.aggregate_mbps
    );
}
