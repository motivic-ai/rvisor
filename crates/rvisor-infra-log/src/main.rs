#![forbid(unsafe_code)]

//! Standalone single-node shard request log server (`rvisor-infra-log`).
//!
//! Usage:
//! ```text
//! rvisor-infra-log --listen <host:port> --state-dir <dir>
//!                  [--addr-file <path>] [--shard-id <u16>]
//!                  [--sync-mode <always|buffered>] [--leader-term <u64>]
//! ```

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::thread;
use std::time::Duration;

use rvisor_infra_log::{LogServer, ShardLog, ShardLogConfig, SharedShardLog, SyncMode};
use rvisor_protocol::{LeaderTerm, ShardId};

struct CliArgs {
    listen: String,
    state_dir: PathBuf,
    addr_file: Option<PathBuf>,
    shard_id: ShardId,
    sync_mode: SyncMode,
    leader_term: LeaderTerm,
}

fn usage() -> &'static str {
    "Usage: rvisor-infra-log --listen <host:port> --state-dir <dir> [--addr-file <path>] [--shard-id <u16>] [--sync-mode <always|buffered>] [--leader-term <u64>]\n\
     Note: --sync-mode always (default) fsyncs every record; --sync-mode buffered flushes every 25ms to page cache (non-fsynced, for benchmarks)."
}

fn parse_args() -> Result<CliArgs, String> {
    let mut args = env::args().skip(1);
    let mut listen: Option<String> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut addr_file: Option<PathBuf> = None;
    let mut shard_id: ShardId = 0;
    let mut sync_mode = SyncMode::Always;
    let mut leader_term = LeaderTerm(1);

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
            "--addr-file" => {
                addr_file =
                    Some(PathBuf::from(args.next().ok_or_else(|| {
                        "--addr-file requires a <path> value".to_string()
                    })?));
            }
            "--shard-id" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--shard-id requires a <u16> value".to_string())?;
                shard_id = raw
                    .parse::<ShardId>()
                    .map_err(|e| format!("invalid --shard-id '{raw}': {e}"))?;
            }
            "--sync-mode" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--sync-mode requires 'always' or 'buffered'".to_string())?;
                sync_mode = match raw.as_str() {
                    "always" => SyncMode::Always,
                    "buffered" => SyncMode::Buffered,
                    other => {
                        return Err(format!(
                            "invalid --sync-mode '{other}' (expected 'always' or 'buffered')"
                        ));
                    }
                };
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
            other => {
                return Err(format!("unknown argument: '{other}'\n{}", usage()));
            }
        }
    }

    let listen = listen.ok_or_else(|| format!("missing required --listen\n{}", usage()))?;
    let state_dir =
        state_dir.ok_or_else(|| format!("missing required --state-dir\n{}", usage()))?;

    Ok(CliArgs {
        listen,
        state_dir,
        addr_file,
        shard_id,
        sync_mode,
        leader_term,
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

    let mut cfg = ShardLogConfig::persistent(&cli.state_dir, cli.shard_id, cli.leader_term);
    cfg.sync_mode = cli.sync_mode;

    let log =
        ShardLog::open_with_config(cfg).map_err(|e| format!("failed to open shard log: {e}"))?;
    let shared = SharedShardLog::new(log);
    let server = LogServer::bind(&cli.listen, shared.clone())
        .map_err(|e| format!("failed to bind {}: {e}", cli.listen))?;
    let bound = server.local_addr();

    if let Some(addr_file) = &cli.addr_file {
        write_addr_file_atomic(addr_file, &bound.to_string())
            .map_err(|e| format!("failed to write addr file {}: {e}", addr_file.display()))?;
    }

    println!("listening={bound}");
    let _ = io::stdout().flush();

    if cli.sync_mode == SyncMode::Buffered {
        loop {
            thread::sleep(Duration::from_millis(25));
            let _ = shared.flush();
        }
    } else {
        loop {
            thread::park();
        }
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("rvisor-infra-log: {err}");
        process::exit(1);
    }
}
