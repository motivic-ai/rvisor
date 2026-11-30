#![forbid(unsafe_code)]

//! `rvisor-infra-scheduler` v0 binary.
//!
//! Usage:
//! ```text
//! rvisor-infra-scheduler --listen <host:port>
//!                        [--state-dir <dir>]
//!                        [--log <host:port>]
//!                        [--addr-file <path>]
//!                        [--lease-duration-ms <ms>]
//!                        [--fence-margin-ms <ms>]
//!                        [--shard-id <u16>]
//!                        [--leader-term <u64>]
//!                        [--batch-room-shards <u16>]
//!                        [--membership-addr <host:port>]
//! ```

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process;
use std::thread;

use rvisor_infra_log::SyncMode;
use rvisor_infra_scheduler::{
    DEFAULT_FENCE_MARGIN_MS, DEFAULT_LEASE_DURATION_MS, DEFAULT_MAX_CONNECTIONS,
    DEFAULT_TELEMETRY_INTERVAL_MS, LogMode, SchedulerConfig, SchedulerServer,
};
use rvisor_protocol::{LeaderTerm, ShardId};

#[derive(Debug, Eq, PartialEq)]
struct CliArgs {
    listen: String,
    state_dir: Option<PathBuf>,
    log_addr: Option<String>,
    addr_file: Option<PathBuf>,
    lease_duration_ms: u64,
    fence_margin_ms: u64,
    shard_id: ShardId,
    leader_term: LeaderTerm,
    batch_room_shards: u16,
    membership_addrs: Vec<SocketAddr>,
}

fn usage() -> &'static str {
    "Usage: rvisor-infra-scheduler --listen <host:port> [--state-dir <dir>] [--log <host:port>] \
     [--addr-file <path>] [--lease-duration-ms <ms>] [--fence-margin-ms <ms>] \
     [--shard-id <u16>] [--leader-term <u64>] [--batch-room-shards <u16>] \
     [--membership-addr <host:port>]"
}

fn resolve_membership_addr(raw: &str) -> Result<SocketAddr, String> {
    if let Ok(addr) = raw.parse::<SocketAddr>() {
        return Ok(addr);
    }
    raw.to_socket_addrs()
        .map_err(|e| format!("invalid --membership-addr '{raw}': {e}"))?
        .next()
        .ok_or_else(|| format!("invalid --membership-addr '{raw}': resolved to no addresses"))
}

fn parse_membership_addrs(raw_list: &str, out: &mut Vec<SocketAddr>) -> Result<(), String> {
    let mut added = 0usize;
    for part in raw_list.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            return Err(format!(
                "invalid --membership-addr '{raw_list}': empty address segment"
            ));
        }
        out.push(resolve_membership_addr(trimmed)?);
        added += 1;
    }
    if added == 0 {
        return Err("invalid --membership-addr: value must not be empty".to_string());
    }
    Ok(())
}

fn parse_args() -> Result<CliArgs, String> {
    let raw: Vec<String> = env::args().skip(1).collect();
    match parse_args_from(&raw)? {
        Some(cli) => Ok(cli),
        None => {
            println!("{}", usage());
            process::exit(0);
        }
    }
}

fn parse_args_from(raw_args: &[String]) -> Result<Option<CliArgs>, String> {
    let mut args = raw_args.iter();
    let mut listen: Option<String> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut log_addr: Option<String> = None;
    let mut addr_file: Option<PathBuf> = None;
    let mut lease_duration_ms = DEFAULT_LEASE_DURATION_MS;
    let mut fence_margin_ms = DEFAULT_FENCE_MARGIN_MS;
    let mut shard_id: ShardId = 0;
    let mut leader_term = LeaderTerm(1);
    let mut batch_room_shards: u16 = 1;
    let mut membership_addrs: Vec<SocketAddr> = Vec::new();

    while let Some(arg) = args.next() {
        let (flag, inline_val) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (arg.as_str(), None),
        };
        let mut next_val = |flag_name: &str, hint: &str| -> Result<String, String> {
            if let Some(v) = inline_val {
                Ok(v.to_string())
            } else {
                args.next()
                    .cloned()
                    .ok_or_else(|| format!("{flag_name} requires a {hint} value"))
            }
        };

        match flag {
            "-h" | "--help" => {
                return Ok(None);
            }
            "--listen" => {
                listen = Some(next_val("--listen", "<host:port>")?);
            }
            "--state-dir" => {
                state_dir = Some(PathBuf::from(next_val("--state-dir", "<dir>")?));
            }
            "--log" => {
                log_addr = Some(next_val("--log", "<host:port>")?);
            }
            "--addr-file" => {
                addr_file = Some(PathBuf::from(next_val("--addr-file", "<path>")?));
            }
            "--lease-duration-ms" => {
                let raw = next_val("--lease-duration-ms", "<ms>")?;
                lease_duration_ms = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --lease-duration-ms '{raw}': {e}"))?;
            }
            "--fence-margin-ms" => {
                let raw = next_val("--fence-margin-ms", "<ms>")?;
                fence_margin_ms = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --fence-margin-ms '{raw}': {e}"))?;
            }
            "--shard-id" => {
                let raw = next_val("--shard-id", "<u16>")?;
                shard_id = raw
                    .parse::<ShardId>()
                    .map_err(|e| format!("invalid --shard-id '{raw}': {e}"))?;
            }
            "--leader-term" => {
                let raw = next_val("--leader-term", "<u64>")?;
                let term = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --leader-term '{raw}': {e}"))?;
                leader_term = LeaderTerm(term);
            }
            "--batch-room-shards" => {
                let raw = next_val("--batch-room-shards", "<u16>")?;
                batch_room_shards =
                    raw.parse::<u16>().ok().filter(|&n| n > 0).ok_or_else(|| {
                        format!("invalid --batch-room-shards '{raw}': want 1..=65535")
                    })?;
            }
            "--membership-addr" => {
                let raw = next_val("--membership-addr", "<host:port>")?;
                parse_membership_addrs(&raw, &mut membership_addrs)?;
            }
            other => {
                return Err(format!("unknown argument: '{other}'\n{}", usage()));
            }
        }
    }

    let listen = listen.ok_or_else(|| format!("missing required --listen\n{}", usage()))?;
    if log_addr.is_none() && state_dir.is_none() {
        return Err(format!(
            "either --state-dir (embedded log) or --log (remote log) is required\n{}",
            usage()
        ));
    }
    if lease_duration_ms == 0 {
        return Err("--lease-duration-ms must be > 0".to_string());
    }
    if fence_margin_ms >= lease_duration_ms {
        return Err(format!(
            "--fence-margin-ms ({fence_margin_ms}) must be strictly less than --lease-duration-ms ({lease_duration_ms})"
        ));
    }

    Ok(Some(CliArgs {
        listen,
        state_dir,
        log_addr,
        addr_file,
        lease_duration_ms,
        fence_margin_ms,
        shard_id,
        leader_term,
        batch_room_shards,
        membership_addrs,
    }))
}

fn write_addr_file_atomic(path: &Path, addr: &str) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        ".{}.tmp.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("addr"),
        process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)?;
        f.write_all(addr.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
    }
    fs::rename(&tmp_path, path)?;
    Ok(())
}

fn run() -> Result<(), String> {
    let cli = parse_args()?;
    let log_mode = if let Some(addr) = cli.log_addr {
        LogMode::Remote { addr }
    } else {
        LogMode::Embedded {
            state_dir: cli.state_dir.expect("validated above"),
            shard_id: cli.shard_id,
            leader_term: cli.leader_term,
            sync_mode: SyncMode::Always,
        }
    };

    let mut cfg = SchedulerConfig::embedded_in_memory(cli.listen);
    cfg.log_mode = log_mode;
    cfg.lease_duration_ms = cli.lease_duration_ms;
    cfg.fence_margin_ms = cli.fence_margin_ms;
    cfg.telemetry_interval_ms = DEFAULT_TELEMETRY_INTERVAL_MS;
    cfg.max_connections = DEFAULT_MAX_CONNECTIONS;
    cfg.batch_room_shards = cli.batch_room_shards;
    cfg.membership_addrs = cli.membership_addrs;

    let server =
        SchedulerServer::start(cfg).map_err(|e| format!("failed to start scheduler: {e}"))?;
    let bound = server.local_addr();

    if let Some(addr_file) = &cli.addr_file {
        write_addr_file_atomic(addr_file, &bound.to_string())
            .map_err(|e| format!("failed to write addr file {}: {e}", addr_file.display()))?;
    }

    println!("listening={bound}");
    let _ = io::stdout().flush();

    // Keep server alive until terminated by signal/parent process.
    let _keep_alive = server;
    loop {
        thread::park();
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("rvisor-infra-scheduler: {err}");
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_repeatable_membership_addr_flag() {
        let args: Vec<String> = vec![
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/unused",
            "--membership-addr",
            "127.0.0.1:7001",
            "--membership-addr=127.0.0.1:7002,127.0.0.1:7003",
        ]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();

        let parsed = parse_args_from(&args).expect("parse").expect("not help");
        assert_eq!(
            parsed.membership_addrs,
            vec![
                "127.0.0.1:7001".parse::<SocketAddr>().unwrap(),
                "127.0.0.1:7002".parse::<SocketAddr>().unwrap(),
                "127.0.0.1:7003".parse::<SocketAddr>().unwrap(),
            ]
        );

        for bad in ["", "   ", ",,,", "127.0.0.1:7001,", ",127.0.0.1:7001"] {
            let bad_args: Vec<String> = vec![
                "--listen".to_owned(),
                "127.0.0.1:0".to_owned(),
                "--state-dir".to_owned(),
                "/tmp/unused".to_owned(),
                "--membership-addr".to_owned(),
                bad.to_owned(),
            ];
            assert!(
                parse_args_from(&bad_args).is_err(),
                "expected parse error for --membership-addr '{bad}'"
            );
        }
    }
}
