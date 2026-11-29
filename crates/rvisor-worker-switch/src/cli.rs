//! CLI entrypoint (`run_cli`) for `rvisor-worker-switch` standalone execution and
//! `rvisor-worker --personality switch` in the single static worker bundle.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::address::{AddressConfig, parse_ipv6_prefix48};
use crate::dns::{InMemoryAliasDirectory, MockUpstreamResolver};
use crate::location::InMemoryLocationDirectory;
use crate::switch::{Switch, SwitchConfig, SystemMonotonicClock};
use crate::tunnel::{TunnelTransport, UdpTunnelTransport};

const USAGE: &str = "\
Usage: rvisor-worker-switch [OPTIONS]

Per-machine virtual switch, tunneling, egress policy, and DNS proxy daemon.

Options:
  --worker-id <u64>           Worker ID (default: 1)
  --region-id <u16>           Region ID (default: 1)
  --listen <ip:port>          UDP tunnel bind address (default: 127.0.0.1:0)
  --private-prefix <ipv6/48>  Private sandbox /48 IPv6 prefix (default: fd00:0:1::/48)
  --control-prefix <ipv6/48>  Control-endpoint /48 IPv6 prefix (default: fd00:0:2::/48)
  --self-check                Bind, validate config, print bound address, and exit 0
  -V, --version               Print version and exit
  -h, --help                  Print this help message and exit";

/// CLI entrypoint usable both from `src/main.rs` and from `rvisor-worker --personality switch`.
pub fn run_cli(args: &[String]) -> Result<(), String> {
    let mut worker_id: u64 = 1;
    let mut region_id: u16 = 1;
    let mut listen_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mut addr_cfg = AddressConfig::default();
    let mut self_check = false;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            "-V" | "--version" => {
                println!("rvisor-worker-switch {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--self-check" => {
                self_check = true;
                i += 1;
            }
            "--worker-id" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --worker-id".to_owned())?;
                worker_id = val
                    .parse()
                    .map_err(|e| format!("invalid --worker-id `{val}`: {e}"))?;
                i += 2;
            }
            "--region-id" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --region-id".to_owned())?;
                region_id = val
                    .parse()
                    .map_err(|e| format!("invalid --region-id `{val}`: {e}"))?;
                i += 2;
            }
            "--listen" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --listen".to_owned())?;
                listen_addr = val
                    .parse()
                    .map_err(|e| format!("invalid --listen `{val}`: {e}"))?;
                i += 2;
            }
            "--private-prefix" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --private-prefix".to_owned())?;
                addr_cfg.private_prefix = parse_ipv6_prefix48(val)?;
                i += 2;
            }
            "--control-prefix" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --control-prefix".to_owned())?;
                addr_cfg.control_prefix = parse_ipv6_prefix48(val)?;
                i += 2;
            }
            other => {
                return Err(format!(
                    "unknown argument `{other}` (run with --help for usage)"
                ));
            }
        }
    }

    addr_cfg.validate().map_err(str::to_owned)?;

    let mut cfg = SwitchConfig::new(worker_id, region_id, [0x55u8; 32], [0xAAu8; 32]);
    cfg.address_config = addr_cfg;

    let transport = Arc::new(
        UdpTunnelTransport::bind(listen_addr)
            .map_err(|e| format!("failed to bind UDP tunnel socket {listen_addr}: {e}"))?,
    );
    let bound = transport.local_addr();

    let switch = Switch::new(
        cfg,
        transport,
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        Arc::new(SystemMonotonicClock::new()),
        None,
    )
    .map_err(|e| format!("failed to initialize switch: {e}"))?;

    println!(
        "rvisor-worker-switch ready worker_id={worker_id} region_id={region_id} tunnel={bound}"
    );

    if self_check {
        return Ok(());
    }

    let stop = AtomicBool::new(false);
    switch.run_until(&stop, Duration::from_millis(1));
    Ok(())
}
