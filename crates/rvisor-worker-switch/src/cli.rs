//! CLI entrypoint (`run_cli`) for `rvisor-worker-switch` standalone execution and
//! `rvisor-worker --personality switch` in the single static worker bundle.

use std::fs::File;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;

use ring::rand::{SecureRandom, SystemRandom};
use rustix::fs::OFlags;
use rvisor_protocol::BINARY_VERSION_TAG;

use crate::address::{AddressConfig, parse_ipv6_prefix48};
use crate::crypto::{derive_subkey, intra_region_mac_key};
use crate::dns::{InMemoryAliasDirectory, MockUpstreamResolver};
use crate::egress_proxy::{
    DEFAULT_EGRESS_PROXY_GATEWAY_IP, EgressProxyAdminServer, EgressProxyConfig, EgressProxyServer,
    egress_proxy_uplink_redirect,
};
use crate::location::InMemoryLocationDirectory;
use crate::policy::IpCidr;
use crate::switch::{Switch, SwitchConfig, SystemMonotonicClock};
use crate::tunnel::{TunnelTransport, UdpTunnelTransport};
use crate::uplink::{HostSocketUplink, HostUplinkConfig};

const USAGE: &str = "\
Usage: rvisor-worker-switch [OPTIONS]

Per-machine virtual switch, tunneling, egress policy, and DNS proxy daemon.

Options:
  --worker-id <u64>           Worker ID (default: 1)
  --region <u16>              Region ID (default: 1)
  --listen <ip:port>          UDP tunnel bind address (default: 127.0.0.1:0)
  --private-prefix <ipv6/48>  Private sandbox /48 IPv6 prefix (default: fd00:7276::/48)
  --control-prefix <ipv6/48>  Control-endpoint /48 IPv6 prefix (default: fd00:7276:1::/48)
  --tunnel-key-file <path>    64 hex digits, required to start without --self-check
  --egress-proxy-listen <ip:port>
                              Bind switch-hosted MITM egress secret-injection proxy
  --egress-proxy-admin-socket <path>
                              Unix-socket admin RPC for egress proxy (requires --egress-proxy-listen)
  --egress-proxy-gateway-ip <ip>
                              Sandbox-visible egress proxy gateway IP (default: 100.64.0.1)
  --egress-proxy-allow-private-upstreams
                              Allow private/loopback upstreams on egress proxy (testing only)
  --self-check                Bind, validate config, print bound address, and exit 0
  -V, --version               Print version and exit
  -h, --help                  Print this help message and exit";

fn version_string() -> String {
    rvisor_common::cli::format_version("rvisor-worker-switch", BINARY_VERSION_TAG)
}

#[derive(Debug, Eq, PartialEq)]
struct CliOptions<'a> {
    worker_id: u64,
    region_id: u16,
    listen_addr: SocketAddr,
    addr_cfg: AddressConfig,
    self_check: bool,
    tunnel_key_file: Option<&'a Path>,
    egress_proxy_listen: Option<SocketAddr>,
    egress_proxy_admin_socket: Option<&'a Path>,
    egress_proxy_gateway_ip: Option<IpAddr>,
    egress_proxy_allow_private_upstreams: bool,
}

#[derive(Debug, Eq, PartialEq)]
enum CliAction<'a> {
    Help,
    Version,
    Run(CliOptions<'a>),
}

fn take_value<'a>(
    args: &'a [String],
    i: &mut usize,
    flag: &str,
    inline_val: Option<&'a str>,
) -> Result<&'a str, String> {
    let val = match inline_val {
        Some(v) => {
            *i += 1;
            v
        }
        None => {
            let v = args
                .get(*i + 1)
                .map(String::as_str)
                .ok_or_else(|| format!("missing value for {flag}"))?;
            *i += 2;
            v
        }
    };
    if val.is_empty() {
        return Err(format!("missing value for {flag}"));
    }
    Ok(val)
}

fn parse_cli_args(args: &[String]) -> Result<CliAction<'_>, String> {
    let mut worker_id: u64 = 1;
    let mut region_id: u16 = 1;
    let mut listen_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mut addr_cfg = AddressConfig::default();
    let mut self_check = false;
    let mut tunnel_key_file = None;
    let mut egress_proxy_listen = None;
    let mut egress_proxy_admin_socket = None;
    let mut egress_proxy_gateway_ip = None;
    let mut egress_proxy_allow_private_upstreams = false;

    let mut i = 0usize;
    while i < args.len() {
        let raw = args[i].as_str();
        let (flag, inline_val) = match raw.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (raw, None),
        };
        match flag {
            "-h" | "--help" if inline_val.is_none() => return Ok(CliAction::Help),
            "-V" | "--version" if inline_val.is_none() => return Ok(CliAction::Version),
            "--self-check" if inline_val.is_none() => {
                self_check = true;
                i += 1;
            }
            "--worker-id" => {
                let val = take_value(args, &mut i, "--worker-id", inline_val)?;
                worker_id = val
                    .parse()
                    .map_err(|e| format!("invalid --worker-id `{val}`: {e}"))?;
            }
            "--tunnel-key-file" => {
                let path = take_value(args, &mut i, "--tunnel-key-file", inline_val)?;
                tunnel_key_file = Some(Path::new(path));
            }
            "--region" => {
                let val = take_value(args, &mut i, "--region", inline_val)?;
                region_id = val
                    .parse()
                    .map_err(|e| format!("invalid --region `{val}`: {e}"))?;
            }
            "--listen" => {
                let val = take_value(args, &mut i, "--listen", inline_val)?;
                listen_addr = rvisor_common::cli::parse_socket_addr(val)
                    .map_err(|e| format!("invalid --listen `{val}`: {e}"))?;
            }
            "--private-prefix" => {
                let val = take_value(args, &mut i, "--private-prefix", inline_val)?;
                addr_cfg.private_prefix = parse_ipv6_prefix48(val)?;
            }
            "--control-prefix" => {
                let val = take_value(args, &mut i, "--control-prefix", inline_val)?;
                addr_cfg.control_prefix = parse_ipv6_prefix48(val)?;
            }
            "--egress-proxy-listen" => {
                let val = take_value(args, &mut i, "--egress-proxy-listen", inline_val)?;
                let addr = rvisor_common::cli::parse_socket_addr(val)
                    .map_err(|e| format!("invalid --egress-proxy-listen `{val}`: {e}"))?;
                egress_proxy_listen = Some(addr);
            }
            "--egress-proxy-admin-socket" => {
                let path = take_value(args, &mut i, "--egress-proxy-admin-socket", inline_val)?;
                egress_proxy_admin_socket = Some(Path::new(path));
            }
            "--egress-proxy-gateway-ip" => {
                let val = take_value(args, &mut i, "--egress-proxy-gateway-ip", inline_val)?;
                let ip = val
                    .parse::<IpAddr>()
                    .map_err(|e| format!("invalid --egress-proxy-gateway-ip `{val}`: {e}"))?;
                egress_proxy_gateway_ip = Some(ip);
            }
            "--egress-proxy-allow-private-upstreams" if inline_val.is_none() => {
                egress_proxy_allow_private_upstreams = true;
                i += 1;
            }
            _ => {
                return Err(format!(
                    "unknown argument `{raw}` (run with --help for usage)"
                ));
            }
        }
    }

    addr_cfg.validate().map_err(str::to_owned)?;

    if egress_proxy_admin_socket.is_some() && egress_proxy_listen.is_none() {
        return Err("--egress-proxy-admin-socket requires --egress-proxy-listen".to_owned());
    }
    if egress_proxy_gateway_ip.is_some() && egress_proxy_listen.is_none() {
        return Err("--egress-proxy-gateway-ip requires --egress-proxy-listen".to_owned());
    }
    if egress_proxy_allow_private_upstreams && egress_proxy_listen.is_none() {
        return Err(
            "--egress-proxy-allow-private-upstreams requires --egress-proxy-listen".to_owned(),
        );
    }

    Ok(CliAction::Run(CliOptions {
        worker_id,
        region_id,
        listen_addr,
        addr_cfg,
        self_check,
        tunnel_key_file,
        egress_proxy_listen,
        egress_proxy_admin_socket,
        egress_proxy_gateway_ip,
        egress_proxy_allow_private_upstreams,
    }))
}

fn parse_tunnel_key(raw: &[u8]) -> Result<[u8; 32], &'static str> {
    let hex = raw.strip_suffix(b"\n").unwrap_or(raw);
    if hex.len() != 64 {
        return Err(
            "--tunnel-key-file requires exactly 64 hex digits and an optional final newline",
        );
    }
    let hex_str =
        std::str::from_utf8(hex).map_err(|_| "--tunnel-key-file contains a non-hex character")?;
    let key = rvisor_common::hex::decode_array::<32>(hex_str)
        .map_err(|_| "--tunnel-key-file contains a non-hex character")?;
    if key == [0; 32] {
        return Err("--tunnel-key-file must not contain an all-zero key");
    }
    Ok(key)
}

fn read_tunnel_key_file(path: &Path) -> Result<[u8; 32], String> {
    let read_error = |e: std::io::Error| format!("cannot read --tunnel-key-file: {e}");
    let file = File::options()
        .read(true)
        .custom_flags(OFlags::NONBLOCK.bits() as i32)
        .open(path)
        .map_err(read_error)?;
    if !file.metadata().map_err(read_error)?.is_file() {
        return Err("--tunnel-key-file must be a regular file".into());
    }
    // One byte past the longest valid file suffices to reject oversized input.
    let mut raw = Vec::with_capacity(66);
    file.take(66).read_to_end(&mut raw).map_err(read_error)?;
    Ok(parse_tunnel_key(&raw)?)
}

fn build_switch_config(
    worker_id: u64,
    region_id: u16,
    address_config: AddressConfig,
    tunnel_key_file: Option<&Path>,
    self_check: bool,
    egress_proxy_gateway_ip: Option<IpAddr>,
) -> Result<SwitchConfig, String> {
    let tunnel_key = match tunnel_key_file {
        Some(path) => read_tunnel_key_file(path)?,
        None => {
            if !self_check {
                return Err("--tunnel-key-file is required to start the switch".into());
            }
            let mut key = [0; 32];
            SystemRandom::new()
                .fill(&mut key)
                .map_err(|_| "failed to generate a temporary self-check key")?;
            key
        }
    };
    let mut cfg = SwitchConfig::new(
        worker_id,
        region_id,
        tunnel_key,
        derive_subkey(&tunnel_key, b"rvisor-worker switch policy tokens"),
    );
    cfg.tunnel_crypto.intra_region_key = Some(intra_region_mac_key(&tunnel_key));
    cfg.address_config = address_config;
    if let Some(gw_ip) = egress_proxy_gateway_ip {
        let cidr = match gw_ip {
            IpAddr::V4(v4) => IpCidr::v4(v4, 32),
            IpAddr::V6(v6) => IpCidr::v6(v6, 128),
        };
        cfg.special_egress_allow.push(cidr);
    }
    Ok(cfg)
}

/// CLI entrypoint usable both from `src/main.rs` and from `rvisor-worker --personality switch`.
pub fn run_cli(args: &[String]) -> Result<(), String> {
    let opts = match parse_cli_args(args)? {
        CliAction::Help => {
            println!("{USAGE}");
            return Ok(());
        }
        CliAction::Version => {
            println!("{}", version_string());
            return Ok(());
        }
        CliAction::Run(opts) => opts,
    };

    let gateway_ip = opts.egress_proxy_listen.map(|_| {
        opts.egress_proxy_gateway_ip
            .unwrap_or(DEFAULT_EGRESS_PROXY_GATEWAY_IP)
    });

    let cfg = build_switch_config(
        opts.worker_id,
        opts.region_id,
        opts.addr_cfg,
        opts.tunnel_key_file,
        opts.self_check,
        gateway_ip,
    )?;

    let transport = Arc::new(
        UdpTunnelTransport::bind(opts.listen_addr)
            .map_err(|e| format!("failed to bind UDP tunnel socket {}: {e}", opts.listen_addr))?,
    );
    let bound = transport.local_addr();

    let switch = Arc::new(
        Switch::new(
            cfg,
            transport,
            Arc::new(InMemoryLocationDirectory::new()),
            Arc::new(InMemoryAliasDirectory::new()),
            Arc::new(MockUpstreamResolver::new()),
            Arc::new(SystemMonotonicClock::new()),
            None,
        )
        .map_err(|e| format!("failed to initialize switch: {e}"))?,
    );

    let egress_proxy = match opts.egress_proxy_listen {
        Some(listen_addr) => {
            let proxy = EgressProxyServer::start(EgressProxyConfig {
                listen_addr,
                allow_private_upstreams: opts.egress_proxy_allow_private_upstreams,
                ..EgressProxyConfig::default()
            })
            .map_err(|e| format!("failed to start egress proxy on {listen_addr}: {e}"))?;
            Some(Arc::new(proxy))
        }
        None => None,
    };

    let uplink = match (gateway_ip, egress_proxy.as_ref()) {
        (Some(gw), Some(proxy)) => {
            let uplink_cfg = HostUplinkConfig {
                redirects: vec![egress_proxy_uplink_redirect(gw, proxy.local_addr())],
                ..HostUplinkConfig::default()
            };
            let attached = HostSocketUplink::attach(&switch, uplink_cfg).map_err(|e| {
                format!("failed to attach egress uplink for proxy gateway {gw}: {e}")
            })?;
            Some(attached)
        }
        _ => None,
    };

    let mut egress_proxy_admin = match (opts.egress_proxy_admin_socket, egress_proxy.as_ref()) {
        (Some(sock_path), Some(proxy)) => {
            let gw = gateway_ip.unwrap_or(DEFAULT_EGRESS_PROXY_GATEWAY_IP);
            let admin =
                EgressProxyAdminServer::start(sock_path, Arc::clone(proxy), gw).map_err(|e| {
                    format!(
                        "failed to start egress proxy admin socket {}: {e}",
                        sock_path.display()
                    )
                })?;
            Some(admin)
        }
        _ => None,
    };

    let mut ready_line = format!(
        "rvisor-worker-switch ready worker_id={} region_id={} tunnel={bound}",
        opts.worker_id, opts.region_id
    );
    if let Some(ref proxy) = egress_proxy {
        ready_line.push_str(&format!(" egress_proxy={}", proxy.local_addr()));
    }
    if let Some(ref admin) = egress_proxy_admin {
        ready_line.push_str(&format!(
            " egress_proxy_admin={}",
            admin.socket_path().display()
        ));
    }
    println!("{ready_line}");
    let _ = std::io::stdout().flush();

    if opts.self_check {
        if let Some(mut admin) = egress_proxy_admin.take() {
            admin.shutdown();
        }
        drop(uplink);
        drop(egress_proxy);
        return Ok(());
    }

    switch.run();
    if let Some(mut admin) = egress_proxy_admin.take() {
        admin.shutdown();
    }
    drop(uplink);
    drop(egress_proxy);
    Ok(())
}

#[cfg(test)]
#[path = "../tests/support/temp_dir.rs"]
mod temp_dir;

#[cfg(test)]
#[path = "cli_test.rs"]
mod tests;
