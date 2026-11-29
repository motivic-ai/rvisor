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
//! ```

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::thread;

use rvisor_infra_log::SyncMode;
use rvisor_infra_scheduler::{
    DEFAULT_FENCE_MARGIN_MS, DEFAULT_LEASE_DURATION_MS, DEFAULT_MAX_CONNECTIONS,
    DEFAULT_TELEMETRY_INTERVAL_MS, LogMode, SchedulerConfig, SchedulerServer,
};
use rvisor_protocol::{LeaderTerm, ShardId};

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
}

fn usage() -> &'static str {
    "Usage: rvisor-infra-scheduler --listen <host:port> [--state-dir <dir>] [--log <host:port>] \
     [--addr-file <path>] [--lease-duration-ms <ms>] [--fence-margin-ms <ms>] \
     [--shard-id <u16>] [--leader-term <u64>] [--batch-room-shards <u16>]"
}

fn parse_args() -> Result<CliArgs, String> {
    let mut args = env::args().skip(1);
    let mut listen: Option<String> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut log_addr: Option<String> = None;
    let mut addr_file: Option<PathBuf> = None;
    let mut lease_duration_ms = DEFAULT_LEASE_DURATION_MS;
    let mut fence_margin_ms = DEFAULT_FENCE_MARGIN_MS;
    let mut shard_id: ShardId = 0;
    let mut leader_term = LeaderTerm(1);
    let mut batch_room_shards: u16 = 1;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{}", usage());
                process::exit(0);
            }
            "--listen" => {
                listen = Some(
                    args.next()
                        .ok_or_else(|| "--listen requires a <host:port> value".to_string())?,
                );
            }
            "--state-dir" => {
                state_dir =
                    Some(PathBuf::from(args.next().ok_or_else(|| {
                        "--state-dir requires a <dir> value".to_string()
                    })?));
            }
            "--log" => {
                log_addr = Some(
                    args.next()
                        .ok_or_else(|| "--log requires a <host:port> value".to_string())?,
                );
            }
            "--addr-file" => {
                addr_file =
                    Some(PathBuf::from(args.next().ok_or_else(|| {
                        "--addr-file requires a <path> value".to_string()
                    })?));
            }
            "--lease-duration-ms" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--lease-duration-ms requires a <ms> value".to_string())?;
                lease_duration_ms = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --lease-duration-ms '{raw}': {e}"))?;
            }
            "--fence-margin-ms" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--fence-margin-ms requires a <ms> value".to_string())?;
                fence_margin_ms = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --fence-margin-ms '{raw}': {e}"))?;
            }
            "--shard-id" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--shard-id requires a <u16> value".to_string())?;
                shard_id = raw
                    .parse::<ShardId>()
                    .map_err(|e| format!("invalid --shard-id '{raw}': {e}"))?;
            }
            "--leader-term" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--leader-term requires a <u64> value".to_string())?;
                let term = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --leader-term '{raw}': {e}"))?;
                leader_term = LeaderTerm(term);
            }
            "--batch-room-shards" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--batch-room-shards requires a <u16> value".to_string())?;
                batch_room_shards =
                    raw.parse::<u16>().ok().filter(|&n| n > 0).ok_or_else(|| {
                        format!("invalid --batch-room-shards '{raw}': want 1..=65535")
                    })?;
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

    Ok(CliArgs {
        listen,
        state_dir,
        log_addr,
        addr_file,
        lease_duration_ms,
        fence_margin_ms,
        shard_id,
        leader_term,
        batch_room_shards,
    })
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

    let cfg = SchedulerConfig {
        listen: cli.listen,
        log_mode,
        lease_duration_ms: cli.lease_duration_ms,
        fence_margin_ms: cli.fence_margin_ms,
        telemetry_interval_ms: DEFAULT_TELEMETRY_INTERVAL_MS,
        max_connections: DEFAULT_MAX_CONNECTIONS,
        batch_room_shards: cli.batch_room_shards,
    };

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
