//! CLI entrypoint (`run_cli`) for `rvisor-worker-switch` standalone execution and
//! `rvisor-worker --personality switch` in the single static worker bundle.

use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;

use ring::rand::{SecureRandom, SystemRandom};
use rustix::fs::OFlags;
use rvisor_protocol::BINARY_VERSION_TAG;

use crate::address::{AddressConfig, parse_ipv6_prefix48};
use crate::crypto::{derive_subkey, intra_region_mac_key};
use crate::dns::{InMemoryAliasDirectory, MockUpstreamResolver};
use crate::location::InMemoryLocationDirectory;
use crate::switch::{Switch, SwitchConfig, SystemMonotonicClock};
use crate::tunnel::{TunnelTransport, UdpTunnelTransport};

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
  --self-check                Bind, validate config, print bound address, and exit 0
  -V, --version               Print version and exit
  -h, --help                  Print this help message and exit";

fn version_string() -> String {
    format!("rvisor-worker-switch {BINARY_VERSION_TAG}")
}

#[derive(Debug, Eq, PartialEq)]
struct CliOptions<'a> {
    worker_id: u64,
    region_id: u16,
    listen_addr: SocketAddr,
    addr_cfg: AddressConfig,
    self_check: bool,
    tunnel_key_file: Option<&'a Path>,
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
                listen_addr = val
                    .parse()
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
            _ => {
                return Err(format!(
                    "unknown argument `{raw}` (run with --help for usage)"
                ));
            }
        }
    }

    addr_cfg.validate().map_err(str::to_owned)?;

    Ok(CliAction::Run(CliOptions {
        worker_id,
        region_id,
        listen_addr,
        addr_cfg,
        self_check,
        tunnel_key_file,
    }))
}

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

    let cfg = build_switch_config(
        opts.worker_id,
        opts.region_id,
        opts.addr_cfg,
        opts.tunnel_key_file,
        opts.self_check,
    )?;

    let transport = Arc::new(
        UdpTunnelTransport::bind(opts.listen_addr)
            .map_err(|e| format!("failed to bind UDP tunnel socket {}: {e}", opts.listen_addr))?,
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
        "rvisor-worker-switch ready worker_id={} region_id={} tunnel={bound}",
        opts.worker_id, opts.region_id
    );

    if opts.self_check {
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

    fn to_args(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn usage_shows_default_address_prefixes() {
        let defaults = AddressConfig::default();
        for (flag, prefix) in [
            ("--private-prefix", defaults.private_prefix),
            ("--control-prefix", defaults.control_prefix),
        ] {
            let mut octets = [0; 16];
            octets[..6].copy_from_slice(&prefix);
            let address = std::net::Ipv6Addr::from(octets);
            let line = USAGE
                .lines()
                .find(|s| s.trim_start().starts_with(flag))
                .unwrap();
            assert!(
                line.ends_with(&format!("(default: {address}/48)")),
                "{line}"
            );
        }
    }

    #[test]
    fn version_uses_binary_version_tag() {
        assert_eq!(
            version_string(),
            format!("rvisor-worker-switch {BINARY_VERSION_TAG}")
        );
        assert_eq!(parse_cli_args(&to_args(&["-V"])), Ok(CliAction::Version));
        assert_eq!(
            parse_cli_args(&to_args(&["--version"])),
            Ok(CliAction::Version)
        );
        assert_eq!(parse_cli_args(&to_args(&["-h"])), Ok(CliAction::Help));
        assert_eq!(parse_cli_args(&to_args(&["--help"])), Ok(CliAction::Help));
    }

    #[test]
    fn parses_space_separated_and_equals_flags_identically() {
        let space = to_args(&[
            "--worker-id",
            "7",
            "--region",
            "3",
            "--listen",
            "127.0.0.1:4242",
            "--private-prefix",
            "fd00:1111:2222::/48",
            "--control-prefix",
            "fd00:3333:4444::/48",
            "--tunnel-key-file",
            "/tmp/key=1",
            "--self-check",
        ]);
        let equals = to_args(&[
            "--worker-id=7",
            "--region=3",
            "--listen=127.0.0.1:4242",
            "--private-prefix=fd00:1111:2222::/48",
            "--control-prefix=fd00:3333:4444::/48",
            "--tunnel-key-file=/tmp/key=1",
            "--self-check",
        ]);

        let parsed_space = parse_cli_args(&space).unwrap();
        let parsed_equals = parse_cli_args(&equals).unwrap();
        assert_eq!(parsed_space, parsed_equals);

        let CliAction::Run(opts) = parsed_equals else {
            panic!("expected Run action");
        };
        assert_eq!(opts.worker_id, 7);
        assert_eq!(opts.region_id, 3);
        assert_eq!(opts.listen_addr, "127.0.0.1:4242".parse().unwrap());
        assert_eq!(
            opts.addr_cfg.private_prefix,
            parse_ipv6_prefix48("fd00:1111:2222::/48").unwrap()
        );
        assert_eq!(
            opts.addr_cfg.control_prefix,
            parse_ipv6_prefix48("fd00:3333:4444::/48").unwrap()
        );
        assert_eq!(opts.tunnel_key_file, Some(Path::new("/tmp/key=1")));
        assert!(opts.self_check);
    }

    #[test]
    fn rejects_missing_empty_and_unknown_cli_arguments() {
        for flag in [
            "--worker-id",
            "--region",
            "--listen",
            "--private-prefix",
            "--control-prefix",
            "--tunnel-key-file",
        ] {
            assert_eq!(
                parse_cli_args(&to_args(&[flag])),
                Err(format!("missing value for {flag}"))
            );
            assert_eq!(
                parse_cli_args(&to_args(&[&format!("{flag}=")])),
                Err(format!("missing value for {flag}"))
            );
            assert_eq!(
                parse_cli_args(&to_args(&[flag, ""])),
                Err(format!("missing value for {flag}"))
            );
        }

        // Invalid typed values
        assert!(
            parse_cli_args(&to_args(&["--region=abc"]))
                .unwrap_err()
                .starts_with("invalid --region `abc`:")
        );
        assert!(
            parse_cli_args(&to_args(&["--worker-id=nope"]))
                .unwrap_err()
                .starts_with("invalid --worker-id `nope`:")
        );
        assert!(
            parse_cli_args(&to_args(&["--listen=not-an-addr"]))
                .unwrap_err()
                .starts_with("invalid --listen `not-an-addr`:")
        );

        // Deprecated --region-id and unexpected inline values on boolean flags are rejected.
        for bad in [
            "--region-id",
            "--region-id=1",
            "--self-check=true",
            "--version=1",
            "--help=1",
            "--bogus",
        ] {
            let err = parse_cli_args(&to_args(&[bad])).unwrap_err();
            assert!(
                err.contains(&format!("unknown argument `{bad}`")),
                "unexpected error for {bad}: {err}"
            );
        }
    }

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
            assert_eq!(parse_tunnel_key(raw.as_bytes()), Err(expected));
        }
        let mut invalid_bytes = hex.into_bytes();
        invalid_bytes[1] = 0xff;
        assert_eq!(parse_tunnel_key(&invalid_bytes), Err(non_hex));
    }

    #[test]
    fn unreadable_tunnel_key_names_the_flag() {
        let dir = temp_dir::TempDirGuard::new("unreadable");
        let path = dir.0.join("missing");
        let os_error = File::open(&path).unwrap_err();
        let err = read_tunnel_key_file(&path).unwrap_err();
        assert_eq!(err, format!("cannot read --tunnel-key-file: {os_error}"));
    }

    #[test]
    fn switch_config_uses_tunnel_key_and_derived_policy_key() {
        let dir = temp_dir::TempDirGuard::new("config");
        let path = dir.0.join("key");
        let key = std::array::from_fn(|i| i as u8);
        std::fs::write(
            &path,
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
        )
        .unwrap();
        let cfg = build_switch_config(9, 2, AddressConfig::default(), Some(&path), false).unwrap();
        assert_eq!(
            cfg.tunnel_crypto.intra_region_key,
            Some(intra_region_mac_key(&key))
        );
        assert_eq!(cfg.tunnel_crypto.inter_region_key, key);
        assert_eq!(
            cfg.policy_token_key,
            derive_subkey(&key, b"rvisor-worker switch policy tokens")
        );
    }
}
