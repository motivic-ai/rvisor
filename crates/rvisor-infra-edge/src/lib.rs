#![forbid(unsafe_code)]

//! Regional stateless L3/L4 edge router, cross-region hairpin relay (L10),
//! egress port-block allocator (T10), shared-IPv4 port-443 SNI TCP proxy tier (T7b),
//! and resumable exec/PTY control stream router (T7c).

pub mod api_client;
pub mod attach_proxy;
pub mod blackout;
pub mod control_stream;
pub mod crypto;
pub mod load_report;
pub mod location_directory;
pub mod packet;
pub mod port_blocks;
pub mod proxy_tier;
pub mod router;
pub mod service_domains;
pub mod service_router;
mod service_router_tun;
pub mod sni_proxy;
pub mod svid_mtls;
pub mod tun_uplink;
pub mod tunnel;

pub use crate::service_router::DEFAULT_SERVICE_AUTH_REQUIRED;

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch};

use crate::api_client::{
    ApiClientConfig, ApiIngressDirectory, ApiIngressDirectoryConfig, ApiReplicaWakeup,
    AsyncRemoteSignerConfig, AsyncRemoteSignerPool, HttpRemoteSignBackend, ServiceAuthFeed,
    ServiceAuthFeedConfig, base64_decode,
};
use crate::load_report::{
    DEFAULT_LOAD_REPORT_PERIOD, LoadReporter, LoadReporterConfig, MAX_LOAD_REPORT_PERIOD_MS,
    MIN_LOAD_REPORT_PERIOD_MS,
};
use crate::packet::build_ipv4_tcp_packet;
use crate::port_blocks::{
    BenchmarkProfile, Decision7BenchmarkReport, PoolConfig, PoolId, PortBlockAllocator,
    run_decision7_benchmark,
};
use crate::proxy_tier::{
    BalancingPolicy, DEFAULT_MAX_COLD_START_TIMEOUT_WITH_REPORTER, HashKeySource, IngressDirectory,
    ReplicaWakeup, ScaleFromZeroConfig, ScaleFromZeroCoordinator, ServicePool,
};
use crate::router::{
    EdgeRouter, EdgeRouterConfig, EdgeUdpNode, FastRouteOutcome, InMemoryDirectory, LookupResult,
    SandboxLocation,
};
use crate::service_router::{
    ServiceAuthConfig, ServiceRouter, ServiceRouterConfig, ServiceTlsConfig, TlsKeySource,
};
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
        "attach-proxy" => run_attach_proxy_cli(&args[1..]),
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
    if args.last().is_some_and(|a| a == "--run-ms") {
        return Err("--run-ms requires a value".into());
    }
    let run_ms = parse_str_flag(args, "--run-ms")
        .map(str::parse::<u64>)
        .transpose()
        .map_err(|e| format!("invalid --run-ms: {e}"))?;

    if !tunnel_bind.ip().is_loopback() {
        return Err(
            "run requires a loopback --tunnel address because it has no same-region tunnel key \
             and accepts unsigned frames. Use service-router --tun --tunnel-key-file for a keyed tunnel."
                .into(),
        );
    }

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

struct ParsedTlsCert {
    hostname: String,
    cert_id: u64,
    cert_chain_der: Vec<Vec<u8>>,
}

fn decode_cert_chain_bytes(raw: &[u8], path: &str) -> Result<Vec<Vec<u8>>, String> {
    if raw.is_empty() {
        return Err(format!("certificate file `{path}` is empty"));
    }
    const BEGIN_MARKER: &str = "-----BEGIN CERTIFICATE-----";
    const END_MARKER: &str = "-----END CERTIFICATE-----";
    if let Ok(text) = std::str::from_utf8(raw)
        && text.contains(BEGIN_MARKER)
    {
        let mut chain = Vec::new();
        let mut rest = text;
        while let Some(start_idx) = rest.find(BEGIN_MARKER) {
            let after_begin = &rest[start_idx + BEGIN_MARKER.len()..];
            let Some(end_idx) = after_begin.find(END_MARKER) else {
                return Err(format!(
                    "malformed PEM certificate in `{path}`: missing `{END_MARKER}`"
                ));
            };
            let b64: String = after_begin[..end_idx]
                .chars()
                .filter(|c| !c.is_ascii_whitespace())
                .collect();
            let der = base64_decode(&b64)
                .map_err(|e| format!("invalid base64 in PEM cert `{path}`: {e}"))?;
            if der.is_empty() {
                return Err(format!("empty PEM certificate block in `{path}`"));
            }
            chain.push(der);
            rest = &after_begin[end_idx + END_MARKER.len()..];
        }
        if chain.is_empty() {
            return Err(format!("no PEM certificate blocks found in `{path}`"));
        }
        return Ok(chain);
    }
    Ok(vec![raw.to_vec()])
}

fn parse_tls_cert_arg(flag: &str, raw: &str) -> Result<ParsedTlsCert, String> {
    let Some((host_raw, rest)) = raw.split_once('=') else {
        return Err(format!(
            "invalid {flag} `{raw}` (expected <hostname=cert_id:der_or_pem_path>)"
        ));
    };
    let hostname = host_raw.trim().to_ascii_lowercase();
    if hostname.is_empty() {
        return Err(format!("invalid {flag} `{raw}`: empty hostname"));
    }
    let Some((cert_id_str, path_str)) = rest.split_once(':') else {
        return Err(format!(
            "invalid {flag} `{raw}` (expected <hostname=cert_id:der_or_pem_path>)"
        ));
    };
    let cert_id: u64 = cert_id_str
        .trim()
        .parse()
        .map_err(|e| format!("invalid cert_id in {flag} `{raw}`: {e}"))?;
    let path = path_str.trim();
    if path.is_empty() {
        return Err(format!("invalid {flag} `{raw}`: empty certificate path"));
    }
    let bytes = std::fs::read(path)
        .map_err(|e| format!("failed to read certificate file `{path}` for {flag}: {e}"))?;
    let cert_chain_der = decode_cert_chain_bytes(&bytes, path)?;
    Ok(ParsedTlsCert {
        hostname,
        cert_id,
        cert_chain_der,
    })
}

fn configure_api_client_token(
    mut client: ApiClientConfig,
    token: &str,
    force_bearer: bool,
) -> ApiClientConfig {
    if force_bearer || token.starts_with("rvrt_") {
        client = client.with_bearer_token(token);
    } else {
        client = client.with_ingress_signer_token(token);
    }
    client
}

const SERVICE_ROUTER_VALUE_FLAGS: &[&str] = &[
    "--api",
    "--api-token",
    "--api-token-file",
    "--auth-poll-ms",
    "--backend",
    "--bearer-token",
    "--cold-start-timeout-ms",
    "--drain-timeout-ms",
    "--edge-ingress-addr",
    "--hash-cookie",
    "--hash-header",
    "--host-cache-ttl-ms",
    "--known-host",
    "--listen",
    "--load-bound-pct",
    "--load-report-ms",
    "--load-ttl-ms",
    "--policy",
    "--region",
    "--router-token",
    "--run-ms",
    "--service-domain",
    "--service-id",
    "--tenant-id",
    "--tls-cert",
    "--tls-custom-cert",
    "--tun",
    "--tunnel-bind",
    "--tunnel-key-file",
    "--wakeup-token",
    "--worker-threads",
];

struct ServiceRouterOption<'a> {
    index: usize,
    flag: &'a str,
    value: &'a str,
}

fn service_router_options(args: &[String]) -> Result<Vec<ServiceRouterOption<'_>>, String> {
    let mut options = Vec::new();
    let mut words = args.iter().enumerate();
    while let Some((index, word)) = words.next() {
        let (flag, inline) = word
            .split_once('=')
            .map_or((word.as_str(), None), |(k, v)| (k, Some(v)));
        if !SERVICE_ROUTER_VALUE_FLAGS.contains(&flag) {
            continue;
        }
        let value = if let Some(value) = inline {
            value
        } else {
            let Some((_, value)) = words.next() else {
                return Err(format!("{flag} requires a value"));
            };
            if value.starts_with("--") {
                return Err(format!(
                    "{flag} requires a value (write {flag}=VALUE for a value that starts with --)"
                ));
            }
            value
        };
        options.push(ServiceRouterOption { index, flag, value });
    }
    Ok(options)
}

#[derive(Default)]
struct ServiceRouterCredentials<'a> {
    router: Option<&'a str>,
    api: Option<&'a str>,
    wakeup: Option<&'a str>,
    bearer: Vec<Vec<u8>>,
}

impl<'a> ServiceRouterCredentials<'a> {
    fn redact(options: &[ServiceRouterOption<'a>], masked: &mut [String]) -> Self {
        let mut credentials = Self::default();
        for &ServiceRouterOption { index, flag, value } in options {
            let slot = match flag {
                "--router-token" => Some(&mut credentials.router),
                "--api-token" => Some(&mut credentials.api),
                "--wakeup-token" => Some(&mut credentials.wakeup),
                "--bearer-token" => None,
                _ => continue,
            };
            if masked[index] == flag {
                masked[index + 1] = "<redacted>".to_owned();
            } else {
                masked[index] = format!("{flag}=<redacted>");
            }
            if let Some(slot) = slot {
                slot.get_or_insert(value);
            } else {
                credentials.bearer.push(value.as_bytes().to_vec());
            }
        }
        credentials
    }
}

fn run_service_router_cli(original: &[String]) -> Result<(), String> {
    let options = service_router_options(original)?;
    let mut masked = original.to_vec();
    let credentials = ServiceRouterCredentials::redact(&options, &mut masked);
    let args = masked.as_slice();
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
    let api_host_check = args.iter().any(|a| a == "--api-host-check");
    let scale_from_zero = args.iter().any(|a| a == "--scale-from-zero");
    let tls_remote_signer = args.iter().any(|a| a == "--tls-remote-signer");
    let auth_poll_ms = parse_u64_flag(args, "--auth-poll-ms").unwrap_or(1_000);
    let host_cache_ttl_ms = parse_u64_flag(args, "--host-cache-ttl-ms");
    let sfz_defaults = if scale_from_zero {
        ScaleFromZeroConfig::with_load_reporter()
    } else {
        ScaleFromZeroConfig::default()
    };
    let max_cold_start_timeout_ms =
        u64::try_from(sfz_defaults.max_cold_start_timeout.as_millis()).unwrap_or(u64::MAX);
    let cold_start_timeout_ms = match parse_str_flag(args, "--cold-start-timeout-ms") {
        Some(raw) => {
            let ms: u64 = raw.parse().map_err(|e| {
                format!(
                    "invalid --cold-start-timeout-ms `{raw}` (expected 1..={max_cold_start_timeout_ms} ms): {e}"
                )
            })?;
            if ms == 0 || ms > max_cold_start_timeout_ms {
                if scale_from_zero {
                    return Err(format!(
                        "--cold-start-timeout-ms {ms} is out of range (1..={max_cold_start_timeout_ms} ms)"
                    ));
                }
                let with_reporter_ms =
                    u64::try_from(DEFAULT_MAX_COLD_START_TIMEOUT_WITH_REPORTER.as_millis())
                        .unwrap_or(u64::MAX);
                return Err(format!(
                    "--cold-start-timeout-ms {ms} is out of range (1..={max_cold_start_timeout_ms} ms without --scale-from-zero; up to {with_reporter_ms} ms with --scale-from-zero)"
                ));
            }
            ms
        }
        None => 10_000,
    };
    let load_report_ms = match parse_str_flag(args, "--load-report-ms") {
        Some(raw) => {
            let ms: u64 = raw.parse().map_err(|e| {
                format!(
                    "invalid --load-report-ms `{raw}` (expected {MIN_LOAD_REPORT_PERIOD_MS}..={MAX_LOAD_REPORT_PERIOD_MS} ms): {e}"
                )
            })?;
            if !(MIN_LOAD_REPORT_PERIOD_MS..=MAX_LOAD_REPORT_PERIOD_MS).contains(&ms) {
                return Err(format!(
                    "--load-report-ms {ms} is out of range ({MIN_LOAD_REPORT_PERIOD_MS}..={MAX_LOAD_REPORT_PERIOD_MS} ms)"
                ));
            }
            ms
        }
        None => u64::try_from(DEFAULT_LOAD_REPORT_PERIOD.as_millis()).unwrap_or(5_000),
    };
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
        _ => {
            return Err(
                "invalid --policy (expected round-robin|least-in-flight|bounded-hash|least-loaded)"
                    .into(),
            );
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
    let tokens = credentials.bearer;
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

    let router_token_flag = credentials.router;
    let api_token_flag = credentials.api;
    let api_token_file_flag = parse_str_flag(args, "--api-token-file");
    let token_sources = usize::from(router_token_flag.is_some())
        + usize::from(api_token_flag.is_some())
        + usize::from(api_token_file_flag.is_some());
    if token_sources > 1 {
        return Err(
            "specify at most one of --router-token, --api-token, or --api-token-file".to_owned(),
        );
    }

    let tls_cert_flags = parse_all_str_flags(args, "--tls-cert");
    let tls_custom_cert_flags = parse_all_str_flags(args, "--tls-custom-cert");
    let service_domain = parse_str_flag(args, "--service-domain");
    if api_host_check && api_addr.is_none() {
        return Err("--api-host-check requires --api ADDR".to_owned());
    }
    if api_host_check && !backends.is_empty() {
        return Err(
            "--backend cannot be combined with --api-host-check: the API directory owns pool membership"
                .to_owned(),
        );
    }
    if scale_from_zero && api_addr.is_none() {
        return Err("--scale-from-zero requires --api ADDR".to_owned());
    }
    if scale_from_zero && !api_host_check {
        return Err("--scale-from-zero requires --api-host-check".to_owned());
    }
    if tls_remote_signer && api_addr.is_none() {
        return Err("--tls-remote-signer requires --api ADDR".to_owned());
    }
    if !tls_remote_signer && (!tls_cert_flags.is_empty() || !tls_custom_cert_flags.is_empty()) {
        return Err("--tls-cert / --tls-custom-cert require --tls-remote-signer".to_owned());
    }
    if tls_remote_signer && tls_cert_flags.is_empty() {
        return Err(
            "--tls-remote-signer requires at least one --tls-cert <hostname=cert_id:path>"
                .to_owned(),
        );
    }

    let tun_options = service_router_tun::TunOptions::parse(&options)?;
    let api_client_cfg = match api_addr {
        Some(addr) => {
            let client = ApiClientConfig::new(addr);
            let client = if let Some(tok) = router_token_flag {
                configure_api_client_token(client, tok, true)
            } else if let Some(tok) = api_token_flag {
                configure_api_client_token(client, tok, false)
            } else if let Some(path) = api_token_file_flag {
                let raw = std::fs::read_to_string(path)
                    .map_err(|e| format!("failed to read --api-token-file `{path}`: {e}"))?;
                let tok = raw.trim();
                if tok.is_empty() {
                    return Err(format!("--api-token-file `{path}` is empty"));
                }
                configure_api_client_token(client, tok, false)
            } else if let Ok(env_tok) = std::env::var("RVISOR_ROUTER_TOKEN")
                && !env_tok.trim().is_empty()
            {
                configure_api_client_token(client, env_tok.trim(), true)
            } else {
                client
            };
            Some(client)
        }
        None => None,
    };

    let tun = tun_options
        .map(|options| options.start(api_client_cfg.as_ref()))
        .transpose()?;
    let tun_suffix = tun.as_ref().map_or("", |tun| tun.ready_suffix.as_str());
    let auth_feed = match &api_client_cfg {
        Some(client) => {
            let mut cfg = ServiceAuthFeedConfig::new(client.clone(), &service_id, tenant_id);
            cfg.poll_interval = Duration::from_millis(auth_poll_ms);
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
        policy,
        scale_from_zero,
    ));
    for (idx, addr) in backends.iter().enumerate() {
        pool.add_replica(JobId::new(1, (idx as u64) + 1), *addr);
    }

    let api_directory = if api_host_check {
        let client = api_client_cfg
            .clone()
            .expect("validated --api required for --api-host-check");
        let mut dir_cfg = ApiIngressDirectoryConfig::new(client);
        if let Some(ttl_ms) = host_cache_ttl_ms {
            let ttl = Duration::from_millis(ttl_ms);
            dir_cfg = dir_cfg.with_ttls(ttl, ttl);
        }
        let dir = Arc::new(ApiIngressDirectory::new(dir_cfg));
        dir.adopt_service_pool(Arc::clone(&pool))
            .map_err(|e| format!("adopt service pool: {e}"))?;
        Some(dir)
    } else {
        None
    };

    let service_hosts = api_directory
        .as_ref()
        .map(|dir| Arc::clone(dir) as Arc<dyn IngressDirectory>);

    let (scale_from_zero_cfg, load_reporter) = if scale_from_zero {
        let dir = Arc::clone(
            api_directory
                .as_ref()
                .expect("api_directory created for --api-host-check"),
        );
        let addr = api_addr.expect("validated --api required for --scale-from-zero");
        let wakeup_client = if let Some(wakeup_tok) = credentials.wakeup {
            ApiClientConfig::new(addr).with_bearer_token(wakeup_tok)
        } else {
            api_client_cfg
                .clone()
                .expect("api_client_cfg present with --api")
        };
        let cold_start_timeout = Duration::from_millis(cold_start_timeout_ms);
        let api_wakeup = Arc::new(ApiReplicaWakeup::new(
            wakeup_client.clone(),
            Arc::clone(&dir),
        ));
        let wakeup: Arc<dyn ReplicaWakeup> = Arc::clone(&api_wakeup) as Arc<dyn ReplicaWakeup>;
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout,
                ..ScaleFromZeroConfig::with_load_reporter()
            },
            Arc::clone(&wakeup),
        ));
        api_wakeup.attach_coordinator(Arc::clone(&coord));
        let reporter_cfg = LoadReporterConfig::new(wakeup_client)
            .with_period(Duration::from_millis(load_report_ms));
        let reporter = Arc::new(
            LoadReporter::start(reporter_cfg, &dir, Some(&coord))
                .map_err(|e| format!("start load reporter: {e}"))?,
        );
        (Some((coord, wakeup)), Some(reporter))
    } else {
        (None, None)
    };

    let tls = if tls_remote_signer {
        let client = api_client_cfg
            .clone()
            .expect("validated --api required for --tls-remote-signer");
        let mut primary_certs = Vec::with_capacity(tls_cert_flags.len());
        for raw in &tls_cert_flags {
            primary_certs.push(parse_tls_cert_arg("--tls-cert", raw)?);
        }
        let mut custom_certs = Vec::with_capacity(tls_custom_cert_flags.len());
        for raw in &tls_custom_cert_flags {
            custom_certs.push(parse_tls_cert_arg("--tls-custom-cert", raw)?);
        }

        let backend = Arc::new(HttpRemoteSignBackend::new(client));
        let signer_pool = Arc::new(
            AsyncRemoteSignerPool::start(AsyncRemoteSignerConfig::default(), backend)
                .map_err(|e| format!("start remote signer pool: {e}"))?,
        );

        let mut primary_iter = primary_certs.into_iter();
        let primary = primary_iter
            .next()
            .expect("validated --tls-cert is non-empty");
        let mut tls_cfg = ServiceTlsConfig::remote_signer(
            primary.cert_chain_der,
            Arc::clone(&signer_pool),
            tenant_id,
            primary.hostname,
            primary.cert_id,
        );
        if let Some(domain) = service_domain {
            tls_cfg = tls_cfg.with_service_domain(domain);
        }
        for extra in primary_iter.chain(custom_certs) {
            let host = extra.hostname;
            tls_cfg = tls_cfg.with_custom_domain_cert(
                host.clone(),
                TlsKeySource::RemoteSigner {
                    cert_chain_der: extra.cert_chain_der,
                    signer_pool: Arc::clone(&signer_pool),
                    tenant_id,
                    hostname: host,
                    cert_id: extra.cert_id,
                },
            );
        }
        Some(tls_cfg)
    } else {
        None
    };

    let drain_timeout = Duration::from_millis(drain_timeout_ms);
    let cfg = ServiceRouterConfig {
        service_id: service_id.clone(),
        tenant_id,
        listen_addr,
        worker_threads: worker_threads.max(1),
        tls,
        expect_proxy_v2,
        auth,
        service_hosts,
        drain_timeout,
        upstream_h2_prior_knowledge: upstream_h2,
        scale_from_zero: scale_from_zero_cfg,
        load_reporter,
        load_ttl: Duration::from_millis(load_ttl_ms),
        known_hosts,
        ..ServiceRouterConfig::default()
    };

    let mut router =
        ServiceRouter::start(cfg, pool).map_err(|e| format!("start service-router: {e}"))?;
    let print_ready = |line: std::fmt::Arguments<'_>| {
        writeln!(std::io::stdout().lock(), "{line}")
            .map_err(|e| format!("write service-router ready line: {e}"))
    };
    if api_host_check {
        print_ready(format_args!(
            "rvisor-infra-edge service-router ready service_id={} listen={} policy={} members=api{tun_suffix}",
            service_id,
            router.local_addr(),
            policy_str,
        ))?;
    } else {
        print_ready(format_args!(
            "rvisor-infra-edge service-router ready service_id={} listen={} policy={} backends={}{tun_suffix}",
            service_id,
            router.local_addr(),
            policy_str,
            backends.len()
        ))?;
    }

    if let Some(ms) = run_ms {
        thread::sleep(Duration::from_millis(ms));
        let _ = router.drain_and_shutdown(drain_timeout);
        #[cfg(target_os = "linux")]
        if let Some(mut tun) = tun {
            tun.node.shutdown();
            let _ = writeln!(
                std::io::stdout().lock(),
                "service-router stopped tunnel_auth_drops={}",
                tun.node.stats().tunnel_auth_drops
            );
        }
    } else {
        loop {
            thread::sleep(Duration::from_secs(60));
        }
    }
    Ok(())
}

fn decode_hex_bytes(hex: &str) -> Result<Vec<u8>, String> {
    let s = hex.trim();
    if !s.len().is_multiple_of(2) {
        return Err(format!("hex string `{s}` has odd length"));
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| format!("invalid hex byte `{}`", pair[0] as char))?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| format!("invalid hex byte `{}`", pair[1] as char))?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

fn parse_ticket_pubkey_arg(raw: &str) -> Result<rvisor_infra_svid::AttachTicketPublicKey, String> {
    let (kid_s, hex_s) = raw
        .split_once(':')
        .ok_or_else(|| format!("invalid --ticket-pubkey `{raw}` (expected <kid:hex64>)"))?;
    let kid: u32 = kid_s
        .trim()
        .parse()
        .map_err(|e| format!("invalid kid in --ticket-pubkey `{raw}`: {e}"))?;
    let bytes = decode_hex_bytes(hex_s)?;
    let public_key: [u8; 32] = bytes.try_into().map_err(|v: Vec<u8>| {
        format!(
            "invalid --ticket-pubkey `{raw}`: expected 32-byte Ed25519 key, got {} bytes",
            v.len()
        )
    })?;
    Ok(rvisor_infra_svid::AttachTicketPublicKey { kid, public_key })
}

fn parse_ticket_pubkey_file_arg(
    raw: &str,
) -> Result<rvisor_infra_svid::AttachTicketPublicKey, String> {
    let (kid_s, path) = raw
        .split_once(':')
        .ok_or_else(|| format!("invalid --ticket-pubkey-file `{raw}` (expected <kid:path>)"))?;
    let kid: u32 = kid_s
        .trim()
        .parse()
        .map_err(|e| format!("invalid kid in --ticket-pubkey-file `{raw}`: {e}"))?;
    let data = std::fs::read(path.trim())
        .map_err(|e| format!("failed to read --ticket-pubkey-file `{path}`: {e}"))?;
    let key_bytes = if data.len() == 32 {
        data
    } else if let Ok(text) = std::str::from_utf8(&data) {
        decode_hex_bytes(text)?
    } else {
        return Err(format!(
            "invalid key file `{path}`: expected 32 raw bytes or 64 hex chars"
        ));
    };
    let public_key: [u8; 32] = key_bytes.try_into().map_err(|v: Vec<u8>| {
        format!(
            "invalid key file `{path}`: expected 32-byte Ed25519 key, got {} bytes",
            v.len()
        )
    })?;
    Ok(rvisor_infra_svid::AttachTicketPublicKey { kid, public_key })
}

fn parse_attach_route_arg(raw: &str) -> Result<(JobId, SocketAddr, PlacementEpoch), String> {
    let (job_s, target_s) = raw
        .split_once('=')
        .ok_or_else(|| format!("invalid --route `{raw}` (expected <shard:seq=addr[@epoch]>)"))?;
    let job_id = crate::attach_proxy::parse_job_id_str(job_s)?;
    let (addr_s, epoch) = if let Some((a, ep_s)) = target_s.rsplit_once('@') {
        let ep: u64 = ep_s
            .trim()
            .parse()
            .map_err(|e| format!("invalid epoch in --route `{raw}`: {e}"))?;
        (a.trim(), PlacementEpoch(ep))
    } else {
        (target_s.trim(), PlacementEpoch(1))
    };
    let addr: SocketAddr = addr_s
        .parse()
        .map_err(|e| format!("invalid target addr in --route `{raw}`: {e}"))?;
    Ok((job_id, addr, epoch))
}

fn run_attach_proxy_cli(args: &[String]) -> Result<(), String> {
    let listen_addr: SocketAddr = parse_str_flag(args, "--listen")
        .unwrap_or("127.0.0.1:0")
        .parse()
        .map_err(|e| format!("invalid --listen addr: {e}"))?;
    let connect_timeout_ms = parse_u64_flag(args, "--connect-timeout-ms").unwrap_or(5_000);
    let handshake_timeout_ms = parse_u64_flag(args, "--handshake-timeout-ms").unwrap_or(5_000);
    let run_ms = parse_u64_flag(args, "--run-ms");

    let control_prefix_48: [u8; 6] = if let Some(hex) = parse_str_flag(args, "--control-prefix") {
        let bytes = decode_hex_bytes(hex)?;
        bytes.try_into().map_err(|v: Vec<u8>| {
            format!(
                "invalid --control-prefix `{hex}`: expected 6 bytes (12 hex chars), got {}",
                v.len()
            )
        })?
    } else {
        crate::control_stream::DEFAULT_CONTROL_PREFIX_48
    };

    let warden_auth_key = parse_str_flag(args, "--warden-auth-key")
        .map(|s| s.as_bytes().to_vec())
        .unwrap_or_default();

    let mut keys = Vec::new();
    for raw in parse_all_str_flags(args, "--ticket-pubkey") {
        keys.push(parse_ticket_pubkey_arg(raw)?);
    }
    for raw in parse_all_str_flags(args, "--ticket-pubkey-file") {
        keys.push(parse_ticket_pubkey_file_arg(raw)?);
    }
    let key_count = keys.len();
    let verifier = Arc::new(rvisor_infra_svid::AttachTicketVerifier::new(keys));

    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let route_args = parse_all_str_flags(args, "--route");
    for (idx, raw) in route_args.iter().enumerate() {
        let (job_id, worker_addr, epoch) = parse_attach_route_arg(raw)?;
        dir.set_location(
            job_id,
            LookupResult::Found(SandboxLocation {
                job_id,
                worker_id: (idx as u64) + 1,
                worker_addr,
                epoch,
                network_id: 1,
                region_id: 1,
            }),
        );
    }
    let route_count = route_args.len();

    let cfg = crate::attach_proxy::AttachProxyConfig {
        listen_addr,
        control_prefix_48,
        warden_auth_key,
        connect_timeout: Duration::from_millis(connect_timeout_ms),
        handshake_timeout: Duration::from_millis(handshake_timeout_ms),
        ..crate::attach_proxy::AttachProxyConfig::default()
    };

    let mut proxy = crate::attach_proxy::AttachProxy::start(cfg, verifier, dir)
        .map_err(|e| format!("start attach-proxy: {e}"))?;
    println!(
        "rvisor-infra-edge attach-proxy ready listen={} keys={} routes={}",
        proxy.local_addr(),
        key_count,
        route_count
    );
    let _ = std::io::stdout().flush();

    if let Some(ms) = run_ms {
        thread::sleep(Duration::from_millis(ms));
        proxy.shutdown();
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
         \x20   Development daemon. The unkeyed --tunnel accepts unsigned same-region frames and requires loopback. For a keyed tunnel use service-router --tun --tunnel-key-file.\n\
         \x20 service-router --listen ADDR --service-id ID --policy <round-robin|least-in-flight|bounded-hash|least-loaded> [--backend ADDR ...] [--drain-timeout-ms MS] [--expect-proxy-v2] [--tenant-id N] [--known-host HOST ...] [--bearer-token TOK ... | --public | --api ADDR [--router-token TOK | --api-token TOK | --api-token-file PATH] [--auth-poll-ms MS] [--api-host-check [--host-cache-ttl-ms MS] [--scale-from-zero [--wakeup-token TOK] [--cold-start-timeout-ms MS] [--load-report-ms MS]]] [--tls-remote-signer [--service-domain DOMAIN] --tls-cert HOST=CERT_ID:PATH [--tls-custom-cert HOST=CERT_ID:PATH ...]]] [--worker-threads N] [--run-ms MS]\n\
         \x20   [--tun NAME --tunnel-bind IP:PORT --tunnel-key-file PATH --region ID --edge-ingress-addr IPV6] (requires Linux CAP_NET_ADMIN and --api with a well-formed credential at startup; the key file holds a nonzero key of 64 hex digits with an optional final newline)\n\
         \x20   Every service-router option that takes a value requires an operand. With or without --tun, write --option=VALUE when VALUE starts with --.\n\
         \x20   The edge checks the TUN options and API credential before creating the device. Errors in other options can occur later. Every failed start releases the device.\n\
         \x20   The API's locations route accepts the admin key, the ingress signer token, or a scoped router token for a job in its own service's pool and tenant. Host lookup takes only a bearer token, so give the edge a router token (--router-token; scoped, or the admin key) when both calls are needed.\n\
         \x20   The edge brings up NAME with the fd00:7276:3::/48 ingress address as a /128. Configure the host route with: ip -6 route add fd00:7276::/48 dev NAME src IPV6\n\
         \x20   (with --api-host-check, the API directory owns pool membership and replaces --policy at the first applied lookup; --backend is refused; --scale-from-zero enables the cold-start coordinator and periodic load reporter, raising --cold-start-timeout-ms ceiling from 60000 ms to 600000 ms; --load-report-ms defaults to 5000, range 1000..=20000 so three periods fit the API's 60 s demand entry)\n\
         \x20 attach-proxy [--listen ADDR] [--ticket-pubkey KID:HEX64 ...] [--ticket-pubkey-file KID:PATH ...] [--route SHARD:SEQ=ADDR[@EPOCH] ...] [--control-prefix HEX12] [--warden-auth-key KEY] [--connect-timeout-ms MS] [--handshake-timeout-ms MS] [--run-ms MS]\n\
         \x20 bench-t10 [--full|--quick]              Run T10 Decision 7 port-block strategy benchmark\n\
         \x20 bench-router [--packets N] [--payload B] Measure stateless L3/L4 router throughput\n\
         \x20 bench-sni [--connections N] [--payload B] Measure SNI TCP proxy overhead\n\
         \x20 help                                    Show this usage message"
    );
}

#[cfg(test)]
mod service_router_option_tests {
    use super::*;

    #[test]
    fn value_lookups_have_service_router_option_boundaries() {
        let source = include_str!("lib.rs")
            .split_once("fn run_service_router_cli(")
            .unwrap()
            .1
            .split_once("\nfn ")
            .unwrap()
            .0;
        let compact: String = source.split_whitespace().collect();
        for lookup in ["parse_str_flag(", "parse_all_str_flags(", "parse_u64_flag("] {
            for call in compact.split(lookup).skip(1) {
                let flag = call
                    .split_once(',')
                    .unwrap()
                    .1
                    .strip_prefix('"')
                    .unwrap()
                    .split_once('"')
                    .unwrap()
                    .0;
                assert!(SERVICE_ROUTER_VALUE_FLAGS.contains(&flag), "missing {flag}");
            }
        }
    }

    #[test]
    fn redaction_uses_the_validated_option_boundaries() {
        let args = [
            "--service-id=--tun",
            "--router-token=--policy=secret",
            "--bearer-token",
            "second",
        ]
        .map(str::to_owned);
        let options = service_router_options(&args).unwrap();
        let mut masked = args.clone();
        let credentials = ServiceRouterCredentials::redact(&options, &mut masked);
        assert_eq!(credentials.router, Some("--policy=secret"));
        assert_eq!(credentials.bearer, [b"second"]);
        assert_eq!(
            masked,
            [
                "--service-id=--tun",
                "--router-token=<redacted>",
                "--bearer-token",
                "<redacted>"
            ]
        );
    }
}
