//! Command-line interface for the `rvisor-infra-edge` binary.

use std::collections::HashSet;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rvisor_protocol::{BINARY_VERSION_TAG, JobId, PlacementEpoch};

use crate::api_client::{
    ApiClientConfig, ApiIngressDirectory, ApiIngressDirectoryConfig, ApiReplicaWakeup,
    AsyncRemoteSignerConfig, AsyncRemoteSignerPool, HttpRemoteSignBackend, MemberPushReceiver,
    MemberPushReceiverConfig, ServiceAuthFeed, ServiceAuthFeedConfig, base64_decode,
};
use crate::load_report::{
    DEFAULT_LOAD_REPORT_PERIOD, LoadReporter, LoadReporterConfig, MAX_LOAD_REPORT_PERIOD_MS,
    MIN_LOAD_REPORT_PERIOD_MS,
};
use crate::port_blocks::{PoolConfig, PoolId, PortBlockAllocator};
use crate::proxy_tier::{
    BalancingPolicy, DEFAULT_MAX_COLD_START_TIMEOUT_WITH_REPORTER, HashKeySource, IngressDirectory,
    ReplicaWakeup, ScaleFromZeroConfig, ScaleFromZeroCoordinator, ServicePool,
};
use crate::router::{
    EdgeRouter, EdgeRouterConfig, EdgeUdpNode, InMemoryDirectory, LookupResult, SandboxLocation,
};
use crate::service_router::{
    ServiceAuthConfig, ServiceRouter, ServiceRouterConfig, ServiceTlsConfig, TlsKeySource,
    VariantRoutingSource,
};
use crate::service_router_tun;
use crate::sni_proxy::{InMemorySniDirectory, SniProxyConfig, SniProxyServer};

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
        "-V" | "--version" => {
            println!("rvisor-infra-edge {BINARY_VERSION_TAG}");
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

fn rejected_secret_argv_error(flag: &str) -> Option<&'static str> {
    match flag {
        "--api-token" => Some(
            "--api-token is not accepted on the command line (secrets in argv leak to process lists); \
             use --api-key-file / --api-token-file or RVISOR_API_KEY / RVISOR_ROUTER_TOKEN",
        ),
        "--router-token" => Some(
            "--router-token is not accepted on the command line (secrets in argv leak to process lists); \
             use --router-token-file or RVISOR_ROUTER_TOKEN",
        ),
        "--bearer-token" => Some(
            "--bearer-token is not accepted on the command line (secrets in argv leak to process lists); \
             use --bearer-token-file or RVISOR_BEARER_TOKEN",
        ),
        "--wakeup-token" => Some(
            "--wakeup-token is not accepted on the command line (secrets in argv leak to process lists); \
             use --wakeup-token-file or RVISOR_WAKEUP_TOKEN",
        ),
        "--push-token" => Some(
            "--push-token is not accepted on the command line (secrets in argv leak to process lists); \
             use --push-token-file or RVISOR_PUSH_TOKEN",
        ),
        "--warden-auth-key" => Some(
            "--warden-auth-key is not accepted on the command line (secrets in argv leak to process lists); \
             use --warden-auth-key-file or RVISOR_WARDEN_AUTH_KEY",
        ),
        _ => None,
    }
}

fn read_secret_file(flag: &str, path: &str) -> Result<String, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read {flag} `{path}`: {e}"))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{flag} `{path}` is empty"));
    }
    Ok(trimmed.to_owned())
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
    "--api-addr",
    "--api-key-file",
    "--api-token-file",
    "--auth-poll-ms",
    "--backend",
    "--bearer-token-file",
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
    "--push-listen",
    "--push-token-file",
    "--region",
    "--router-token-file",
    "--run-ms",
    "--service-domain",
    "--service-id",
    "--tenant-id",
    "--tls-cert",
    "--tls-custom-cert",
    "--tun",
    "--tunnel-bind",
    "--tunnel-key-file",
    "--wakeup-token-file",
    "--worker-threads",
];

#[derive(Debug)]
pub(crate) struct ServiceRouterOption<'a> {
    pub(crate) flag: &'a str,
    pub(crate) value: &'a str,
}

fn service_router_options(args: &[String]) -> Result<Vec<ServiceRouterOption<'_>>, String> {
    let mut options = Vec::new();
    let mut words = args.iter();
    while let Some(word) = words.next() {
        let (flag, inline) = word
            .split_once('=')
            .map_or((word.as_str(), None), |(k, v)| (k, Some(v)));
        if let Some(err) = rejected_secret_argv_error(flag) {
            return Err(err.to_owned());
        }
        if !SERVICE_ROUTER_VALUE_FLAGS.contains(&flag) {
            continue;
        }
        let value = if let Some(value) = inline {
            value
        } else {
            let Some(value) = words.next() else {
                return Err(format!("{flag} requires a value"));
            };
            if value.starts_with("--") {
                return Err(format!(
                    "{flag} requires a value (write {flag}=VALUE for a value that starts with --)"
                ));
            }
            value
        };
        options.push(ServiceRouterOption { flag, value });
    }
    Ok(options)
}

fn first_option<'a>(options: &[ServiceRouterOption<'a>], flag: &str) -> Option<&'a str> {
    options.iter().find(|o| o.flag == flag).map(|o| o.value)
}

fn first_u64_option(options: &[ServiceRouterOption<'_>], flag: &str) -> Option<u64> {
    first_option(options, flag).and_then(|v| v.parse().ok())
}

fn all_options<'a>(options: &[ServiceRouterOption<'a>], flag: &str) -> Vec<&'a str> {
    options
        .iter()
        .filter(|o| o.flag == flag)
        .map(|o| o.value)
        .collect()
}

fn run_service_router_cli(args: &[String]) -> Result<(), String> {
    let options = service_router_options(args)?;
    let listen_addr: SocketAddr = first_option(&options, "--listen")
        .unwrap_or("127.0.0.1:0")
        .parse()
        .map_err(|e| format!("invalid --listen addr: {e}"))?;
    let service_id = first_option(&options, "--service-id")
        .unwrap_or("default")
        .to_owned();
    let policy_str = first_option(&options, "--policy").unwrap_or("least-in-flight");
    let drain_timeout_ms = first_u64_option(&options, "--drain-timeout-ms").unwrap_or(30_000);
    let load_ttl_ms = first_u64_option(&options, "--load-ttl-ms").unwrap_or(30_000);
    let load_bound_pct = first_u64_option(&options, "--load-bound-pct").unwrap_or(125) as u32;
    let worker_threads = first_u64_option(&options, "--worker-threads").unwrap_or(1) as usize;
    let expect_proxy_v2 = args.iter().any(|a| a == "--expect-proxy-v2");
    let upstream_h2 = args.iter().any(|a| a == "--upstream-h2");
    let api_host_check = args.iter().any(|a| a == "--api-host-check");
    let scale_from_zero = args.iter().any(|a| a == "--scale-from-zero");
    let tls_remote_signer = args.iter().any(|a| a == "--tls-remote-signer");
    let auth_poll_ms = first_u64_option(&options, "--auth-poll-ms").unwrap_or(1_000);
    let host_cache_ttl_ms = first_u64_option(&options, "--host-cache-ttl-ms");
    let sfz_defaults = if scale_from_zero {
        ScaleFromZeroConfig::with_load_reporter()
    } else {
        ScaleFromZeroConfig::default()
    };
    let max_cold_start_timeout_ms =
        u64::try_from(sfz_defaults.max_cold_start_timeout.as_millis()).unwrap_or(u64::MAX);
    let cold_start_timeout_ms = match first_option(&options, "--cold-start-timeout-ms") {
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
    let load_report_ms = match first_option(&options, "--load-report-ms") {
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
    let run_ms = first_u64_option(&options, "--run-ms");

    let policy = match policy_str {
        "round-robin" => BalancingPolicy::RoundRobin,
        "least-in-flight" => BalancingPolicy::LeastInFlight,
        "bounded-hash" => {
            let key_source = if let Some(hdr) = first_option(&options, "--hash-header") {
                HashKeySource::Header(hdr.to_owned())
            } else if let Some(ck) = first_option(&options, "--hash-cookie") {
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

    let backend_strs = all_options(&options, "--backend");
    let mut backends = Vec::with_capacity(backend_strs.len());
    for raw in backend_strs {
        let addr: SocketAddr = raw
            .parse()
            .map_err(|e| format!("invalid --backend `{raw}`: {e}"))?;
        backends.push(addr);
    }

    let tenant_id = first_u64_option(&options, "--tenant-id").unwrap_or(0);
    let known_hosts: Vec<String> = all_options(&options, "--known-host")
        .into_iter()
        .map(str::to_owned)
        .collect();
    let bearer_token_files = all_options(&options, "--bearer-token-file");
    let public = args.iter().any(|a| a == "--public");
    let api_flag = first_option(&options, "--api");
    let api_addr_flag = first_option(&options, "--api-addr");
    if api_flag.is_some() && api_addr_flag.is_some() {
        return Err("specify at most one of --api or --api-addr".to_owned());
    }
    let api_addr = api_flag
        .or(api_addr_flag)
        .map(|raw| {
            raw.parse::<SocketAddr>()
                .map_err(|e| format!("invalid --api addr: {e}"))
        })
        .transpose()?;
    if api_addr.is_some() && (public || !bearer_token_files.is_empty()) {
        return Err(
            "--api takes auth from the API: drop --public and --bearer-token-file".to_owned(),
        );
    }
    if public && !bearer_token_files.is_empty() {
        return Err("--public and --bearer-token-file contradict each other: pick one".to_owned());
    }

    let mut tokens = Vec::with_capacity(bearer_token_files.len());
    for path in &bearer_token_files {
        let tok = read_secret_file("--bearer-token-file", path)?;
        tokens.push(tok.into_bytes());
    }
    if tokens.is_empty()
        && api_addr.is_none()
        && !public
        && let Ok(env_tok) = std::env::var("RVISOR_BEARER_TOKEN")
        && !env_tok.trim().is_empty()
    {
        tokens.push(env_tok.trim().as_bytes().to_vec());
    }

    let router_token_file_flag = first_option(&options, "--router-token-file");
    let api_token_file_flag = first_option(&options, "--api-token-file");
    let api_key_file_flag = first_option(&options, "--api-key-file");
    let token_sources = usize::from(router_token_file_flag.is_some())
        + usize::from(api_token_file_flag.is_some())
        + usize::from(api_key_file_flag.is_some());
    if token_sources > 1 {
        return Err(
            "specify at most one of --router-token-file, --api-token-file, or --api-key-file"
                .to_owned(),
        );
    }

    let wakeup_token_file_flag = first_option(&options, "--wakeup-token-file");
    let push_listen_addr = first_option(&options, "--push-listen")
        .map(|raw| {
            raw.parse::<SocketAddr>()
                .map_err(|e| format!("invalid --push-listen addr: {e}"))
        })
        .transpose()?;
    let push_token_file_flag = first_option(&options, "--push-token-file");
    let tls_cert_flags = all_options(&options, "--tls-cert");
    let tls_custom_cert_flags = all_options(&options, "--tls-custom-cert");
    let service_domain = first_option(&options, "--service-domain");
    if api_host_check && api_addr.is_none() {
        return Err("--api-host-check requires --api ADDR".to_owned());
    }
    if push_listen_addr.is_some() && !api_host_check {
        return Err("--push-listen requires --api-host-check".to_owned());
    }
    if push_token_file_flag.is_some() && push_listen_addr.is_none() {
        return Err("--push-token-file requires --push-listen ADDR".to_owned());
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
            let client = if let Some(path) = router_token_file_flag {
                let tok = read_secret_file("--router-token-file", path)?;
                configure_api_client_token(client, &tok, true)
            } else if let Some(path) = api_token_file_flag {
                let tok = read_secret_file("--api-token-file", path)?;
                configure_api_client_token(client, &tok, false)
            } else if let Some(path) = api_key_file_flag {
                let tok = read_secret_file("--api-key-file", path)?;
                configure_api_client_token(client, &tok, false)
            } else if let Ok(env_tok) = std::env::var("RVISOR_ROUTER_TOKEN")
                && !env_tok.trim().is_empty()
            {
                configure_api_client_token(client, env_tok.trim(), true)
            } else if let Ok(env_tok) = std::env::var("RVISOR_API_KEY")
                && !env_tok.trim().is_empty()
            {
                configure_api_client_token(client, env_tok.trim(), false)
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
    let variant_routing = api_directory
        .as_ref()
        .and_then(|dir| dir.variant_routing_for_service(&service_id));
    let variant_source = api_directory
        .as_ref()
        .map(|dir| Arc::clone(dir) as Arc<dyn VariantRoutingSource>);

    let (scale_from_zero_cfg, load_reporter) = if scale_from_zero {
        let dir = Arc::clone(
            api_directory
                .as_ref()
                .expect("api_directory created for --api-host-check"),
        );
        let addr = api_addr.expect("validated --api required for --scale-from-zero");
        let wakeup_client = if let Some(path) = wakeup_token_file_flag {
            let tok = read_secret_file("--wakeup-token-file", path)?;
            ApiClientConfig::new(addr).with_bearer_token(tok)
        } else if let Ok(env_tok) = std::env::var("RVISOR_WAKEUP_TOKEN")
            && !env_tok.trim().is_empty()
        {
            ApiClientConfig::new(addr).with_bearer_token(env_tok.trim())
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

    let mut push_receiver = match push_listen_addr {
        Some(listen) => {
            let dir = Arc::clone(
                api_directory
                    .as_ref()
                    .expect("api_directory created for --api-host-check"),
            );
            let push_token = if let Some(path) = push_token_file_flag {
                read_secret_file("--push-token-file", path)?
            } else if let Ok(env_tok) = std::env::var("RVISOR_PUSH_TOKEN")
                && !env_tok.trim().is_empty()
            {
                env_tok.trim().to_owned()
            } else if let Some(tok) = api_client_cfg
                .as_ref()
                .and_then(|c| c.bearer_token.as_deref().or(c.signer_token.as_deref()))
                .map(str::trim)
                .filter(|t| !t.is_empty())
            {
                tok.to_owned()
            } else {
                return Err(
                    "--push-listen requires authentication: provide --push-token-file, \
                     RVISOR_PUSH_TOKEN, or an API/router token"
                        .to_owned(),
                );
            };
            let cfg = MemberPushReceiverConfig::new(listen).with_bearer_token(push_token);
            Some(
                MemberPushReceiver::start(cfg, dir)
                    .map_err(|e| format!("start member push receiver: {e}"))?,
            )
        }
        None => None,
    };
    let push_suffix = push_receiver
        .as_ref()
        .map_or_else(String::new, |r| format!(" push={}", r.local_addr()));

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
        variant_routing,
        variant_source,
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
            "rvisor-infra-edge service-router ready service_id={} listen={} policy={} members=api{tun_suffix}{push_suffix}",
            service_id,
            router.local_addr(),
            policy_str,
        ))?;
    } else {
        print_ready(format_args!(
            "rvisor-infra-edge service-router ready service_id={} listen={} policy={} backends={}{tun_suffix}{push_suffix}",
            service_id,
            router.local_addr(),
            policy_str,
            backends.len()
        ))?;
    }

    if let Some(ms) = run_ms {
        thread::sleep(Duration::from_millis(ms));
        if let Some(mut receiver) = push_receiver.take() {
            receiver.shutdown();
        }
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
    rvisor_common::hex::decode(hex.trim()).map_err(|e| e.to_string())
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
    for word in args {
        let flag = word.split_once('=').map_or(word.as_str(), |(k, _)| k);
        if let Some(err) = rejected_secret_argv_error(flag) {
            return Err(err.to_owned());
        }
    }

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

    let warden_auth_key = if let Some(path) = parse_str_flag(args, "--warden-auth-key-file") {
        read_secret_file("--warden-auth-key-file", path)?.into_bytes()
    } else if let Ok(env_key) = std::env::var("RVISOR_WARDEN_AUTH_KEY")
        && !env_key.trim().is_empty()
    {
        env_key.trim().as_bytes().to_vec()
    } else {
        Vec::new()
    };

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
         \x20 service-router --listen ADDR --service-id ID --policy <round-robin|least-in-flight|bounded-hash|least-loaded> [--backend ADDR ...] [--drain-timeout-ms MS] [--expect-proxy-v2] [--tenant-id N] [--known-host HOST ...] [--bearer-token-file PATH ... | --public | --api|--api-addr ADDR [--router-token-file PATH | --api-key-file PATH | --api-token-file PATH] [--auth-poll-ms MS] [--api-host-check [--host-cache-ttl-ms MS] [--scale-from-zero [--wakeup-token-file PATH] [--cold-start-timeout-ms MS] [--load-report-ms MS]]] [--tls-remote-signer [--service-domain DOMAIN] --tls-cert HOST=CERT_ID:PATH [--tls-custom-cert HOST=CERT_ID:PATH ...]]] [--worker-threads N] [--run-ms MS]\n\
         \x20   [--tun NAME --tunnel-bind IP:PORT --tunnel-key-file PATH --region ID --edge-ingress-addr IPV6] (requires Linux CAP_NET_ADMIN and --api with a well-formed credential at startup; the key file holds a nonzero key of 64 hex digits with an optional final newline)\n\
         \x20   Secrets are never accepted on CLI argv; pass *-file flags or RVISOR_ROUTER_TOKEN / RVISOR_API_KEY / RVISOR_BEARER_TOKEN / RVISOR_WAKEUP_TOKEN.\n\
         \x20   Every service-router option that takes a value requires an operand. With or without --tun, write --option=VALUE when VALUE starts with --.\n\
         \x20   The edge checks the TUN options and API credential before creating the device. Errors in other options can occur later. Every failed start releases the device.\n\
         \x20   The API's locations route accepts the admin key, the ingress signer token, or a scoped router token for a job in its own service's pool and tenant. Host lookup takes only a bearer token, so give the edge a router token (--router-token-file or RVISOR_ROUTER_TOKEN; scoped, or the admin key) when both calls are needed.\n\
         \x20   The edge brings up NAME with the fd00:7276:3::/48 ingress address as a /128. Configure the host route with: ip -6 route add fd00:7276::/48 dev NAME src IPV6\n\
         \x20   (with --api-host-check, the API directory owns pool membership and replaces --policy at the first applied lookup; --backend is refused; --scale-from-zero enables the cold-start coordinator and periodic load reporter, raising --cold-start-timeout-ms ceiling from 60000 ms to 600000 ms; --load-report-ms defaults to 5000, range 1000..=20000 so three periods fit the API's 60 s demand entry)\n\
         \x20 attach-proxy [--listen ADDR] [--ticket-pubkey KID:HEX64 ...] [--ticket-pubkey-file KID:PATH ...] [--route SHARD:SEQ=ADDR[@EPOCH] ...] [--control-prefix HEX12] [--warden-auth-key-file PATH] [--connect-timeout-ms MS] [--handshake-timeout-ms MS] [--run-ms MS]\n\
         \x20 -V, --version                           Print version tag and exit\n\
         \x20 help                                    Show this usage message"
    );
}

#[cfg(test)]
#[path = "cli_test.rs"]
mod tests;
