//! CLI entrypoint (`run_cli`) for `rvisor-worker-switch` standalone execution and
//! `rvisor-worker --personality switch` in the single static worker bundle.

use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use ring::rand::{SecureRandom, SystemRandom};

use crate::address::{AddressConfig, parse_ipv6_prefix48};
use crate::crypto::derive_subkey;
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
  --tunnel-key-file <path>    64 hex digits, required to start without --self-check
  --self-check                Bind, validate config, print bound address, and exit 0
  -V, --version               Print version and exit
  -h, --help                  Print this help message and exit";

fn parse_tunnel_key(raw: &[u8]) -> Result<[u8; 32], &'static str> {
    let hex = raw.strip_suffix(b"\n").unwrap_or(raw);
    if hex.len() != 64 {
        return Err(
            "--tunnel-key-file requires exactly 64 hex digits and an optional final newline",
        );
    }
    let nibble = |b: u8| {
        char::from(b)
            .to_digit(16)
            .ok_or("--tunnel-key-file contains a non-hex character")
    };
    let mut key = [0; 32];
    for (byte, &[hi, lo]) in key.iter_mut().zip(hex.as_chunks::<2>().0) {
        *byte = ((nibble(hi)? << 4) | nibble(lo)?) as u8;
    }
    if key == [0; 32] {
        return Err("--tunnel-key-file must not contain an all-zero key");
    }
    Ok(key)
}

fn read_tunnel_key_file(path: &Path) -> Result<[u8; 32], String> {
    // One byte past the longest valid file suffices to reject oversized input.
    let mut raw = Vec::with_capacity(66);
    File::open(path)
        .and_then(|file| file.take(66).read_to_end(&mut raw))
        .map_err(|e| format!("cannot read --tunnel-key-file: {e}"))?;
    Ok(parse_tunnel_key(&raw)?)
}

fn build_switch_config(
    worker_id: u64,
    region_id: u16,
    address_config: AddressConfig,
    tunnel_key_file: Option<&Path>,
    self_check: bool,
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
    cfg.tunnel_crypto.intra_region_key = Some(tunnel_key);
    cfg.address_config = address_config;
    Ok(cfg)
}

/// CLI entrypoint usable both from `src/main.rs` and from `rvisor-worker --personality switch`.
pub fn run_cli(args: &[String]) -> Result<(), String> {
    let mut worker_id: u64 = 1;
    let mut region_id: u16 = 1;
    let mut listen_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mut addr_cfg = AddressConfig::default();
    let mut self_check = false;
    let mut tunnel_key_file = None;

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
            "--tunnel-key-file" => {
                let path = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --tunnel-key-file".to_owned())?;
                tunnel_key_file = Some(Path::new(path));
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

    let cfg = build_switch_config(worker_id, region_id, addr_cfg, tunnel_key_file, self_check)?;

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

    switch.run();
    Ok(())
}

#[cfg(test)]
#[path = "../tests/support/temp_dir.rs"]
mod temp_dir;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_key_accepts_hex_with_or_without_one_newline() {
        for pair in ["ab", "AB", "aB"] {
            let hex = pair.repeat(32);
            for suffix in ["", "\n"] {
                assert_eq!(
                    parse_tunnel_key((hex.clone() + suffix).as_bytes()),
                    Ok([0xab; 32])
                );
            }
        }
    }

    #[test]
    fn malformed_tunnel_keys_report_only_the_reason() {
        let hex = "e3".repeat(32);
        let length =
            "--tunnel-key-file requires exactly 64 hex digits and an optional final newline";
        let non_hex = "--tunnel-key-file contains a non-hex character";
        let all_zero = "--tunnel-key-file must not contain an all-zero key";
        for (raw, expected) in [
            (String::new(), length),
            (hex[..63].to_owned(), length),
            (format!("{hex}1"), length),
            (format!(" {hex}"), length),
            (format!("{hex} "), length),
            (format!("{hex}\r\n"), length),
            (format!("{hex}\n\n"), length),
            (format!("+{}", &hex[1..]), non_hex),
            (format!("{}g", &hex[..63]), non_hex),
            ("0".repeat(64), all_zero),
        ] {
            let err = parse_tunnel_key(raw.as_bytes()).unwrap_err();
            assert_eq!(err, expected);
            assert!(err.contains("--tunnel-key-file"));
            assert!(raw.is_empty() || !err.contains(&raw));
        }
        let mut invalid_bytes = hex.into_bytes();
        invalid_bytes[1] = 0xff;
        assert_eq!(parse_tunnel_key(&invalid_bytes), Err(non_hex));
    }

    #[test]
    fn unreadable_tunnel_key_names_the_flag() {
        let dir = temp_dir::TempDirGuard::new("unreadable");
        let err = read_tunnel_key_file(&dir.0.join("missing")).unwrap_err();
        assert!(err.starts_with("cannot read --tunnel-key-file: "));
    }

    #[test]
    fn switch_config_uses_tunnel_key_and_derived_policy_key() {
        let dir = temp_dir::TempDirGuard::new("config");
        let path = dir.0.join("key");
        std::fs::write(&path, "1e".repeat(32)).unwrap();
        let cfg = build_switch_config(9, 2, AddressConfig::default(), Some(&path), false).unwrap();
        assert_eq!(cfg.tunnel_crypto.intra_region_key, Some([0x1e; 32]));
        assert_eq!(cfg.tunnel_crypto.inter_region_key, [0x1e; 32]);
        assert_eq!(
            cfg.policy_token_key,
            derive_subkey(&[0x1e; 32], b"rvisor-worker switch policy tokens")
        );
    }
}
