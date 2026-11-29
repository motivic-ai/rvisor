#![forbid(unsafe_code)]

//! Standalone binary entry point for `rvisor-infra-data`.
//!
//! Usage:
//! ```text
//! rvisor-infra-data [--listen <host:port|unix:///path>]
//!                   [--state-dir <dir>] [--blob-dir <dir>] [--addr-file <path>]
//!                   [--region <name>] [--region-id <u32>]
//!                   [--durability <memory|buffered|fdatasync>]
//!                   [--peer <addr>]... [--remote-region <name=addr>]...
//!                   [--blob-spill-threshold <bytes>]
//! ```

use std::collections::HashMap;
use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process;
use std::sync::Arc;

use rvisor_blob::{BlobStore, LocalDirStore, MemoryStore};
use rvisor_infra_data::{
    DEFAULT_BLOB_SPILL_THRESHOLD, DEFAULT_MAX_CONNECTIONS, DataServer, DataService,
    DataServiceConfig, DurabilityMode, ListenEndpoint, LocalWalDataLog, SystemClock,
};

struct CliArgs {
    listen: String,
    state_dir: Option<PathBuf>,
    blob_dir: Option<PathBuf>,
    addr_file: Option<PathBuf>,
    region: String,
    region_id: u32,
    durability: DurabilityMode,
    peers: Vec<String>,
    remote_regions: HashMap<String, String>,
    blob_spill_threshold: usize,
    max_connections: usize,
}

fn usage() -> &'static str {
    "Usage: rvisor-infra-data [OPTIONS]\n\n\
     High-throughput binary RVDT v1 data primitives service.\n\n\
     Options:\n\
       --listen <addr|unix://path>      Listen address (default: 127.0.0.1:0)\n\
       --state-dir <dir>                Persistent WAL state directory (optional for --durability memory)\n\
       --blob-dir <dir>                 Blob spill directory (default: <state-dir>/blobs)\n\
       --addr-file <path>               Atomically write bound address once listening\n\
       --region <name>                  Local region name (default: local)\n\
       --region-id <u32>                Local numeric region ID (default: 1)\n\
       --durability <mode>              WAL mode: memory | buffered | fdatasync (default: fdatasync if --state-dir, else memory)\n\
       --peer <addr>                    Regional replication peer address (repeatable)\n\
       --remote-region <name=addr>      Remote regional leader endpoint (repeatable)\n\
       --blob-spill-threshold <bytes>   Large-value blob spill threshold in bytes (default: 65536)\n\
       --max-connections <count>        Maximum concurrent client connections (default: 1024)\n\
       -h, --help                       Print this help message and exit\n"
}

fn parse_args(args: &[String]) -> Result<Option<CliArgs>, String> {
    let mut listen = String::from("127.0.0.1:0");
    let mut state_dir: Option<PathBuf> = None;
    let mut blob_dir: Option<PathBuf> = None;
    let mut addr_file: Option<PathBuf> = None;
    let mut region = String::from("local");
    let mut region_id = 1u32;
    let mut durability: Option<DurabilityMode> = None;
    let mut peers = Vec::new();
    let mut remote_regions = HashMap::new();
    let mut blob_spill_threshold = DEFAULT_BLOB_SPILL_THRESHOLD;
    let mut max_connections = DEFAULT_MAX_CONNECTIONS;

    let mut i = 0usize;
    while i < args.len() {
        let raw = &args[i];
        if raw == "-h" || raw == "--help" {
            return Ok(None);
        }

        let (flag, inline_val) = match raw.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (raw.as_str(), None),
        };

        let mut next_val = || -> Result<String, String> {
            if let Some(v) = inline_val {
                return Ok(v.to_owned());
            }
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("missing value for `{flag}`"))
        };

        match flag {
            "--listen" => listen = next_val()?,
            "--state-dir" => state_dir = Some(PathBuf::from(next_val()?)),
            "--blob-dir" => blob_dir = Some(PathBuf::from(next_val()?)),
            "--addr-file" => addr_file = Some(PathBuf::from(next_val()?)),
            "--region" => region = next_val()?,
            "--region-id" => {
                let v = next_val()?;
                region_id = v
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --region-id `{v}`"))?;
            }
            "--durability" => {
                let v = next_val()?;
                durability = Some(match v.as_str() {
                    "memory" => DurabilityMode::InMemory,
                    "buffered" => DurabilityMode::WalBuffered,
                    "fdatasync" => DurabilityMode::WalFdatasyncGroupCommit,
                    other => {
                        return Err(format!(
                            "invalid --durability `{other}` (expected memory|buffered|fdatasync)"
                        ));
                    }
                });
            }
            "--peer" => peers.push(next_val()?),
            "--remote-region" => {
                let spec = next_val()?;
                let Some((rname, raddr)) = spec.split_once('=') else {
                    return Err(format!(
                        "invalid --remote-region `{spec}` (expected <name>=<addr>)"
                    ));
                };
                if rname.is_empty() || raddr.is_empty() {
                    return Err(format!(
                        "invalid --remote-region `{spec}` (name and addr must be non-empty)"
                    ));
                }
                remote_regions.insert(rname.to_owned(), raddr.to_owned());
            }
            "--blob-spill-threshold" => {
                let v = next_val()?;
                blob_spill_threshold = v
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --blob-spill-threshold `{v}`"))?;
            }
            "--max-connections" => {
                let v = next_val()?;
                max_connections = v
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --max-connections `{v}`"))?;
                if max_connections == 0 {
                    return Err("--max-connections must be >= 1".into());
                }
            }
            other => {
                return Err(format!(
                    "unknown argument `{other}`\n\n{}",
                    usage().trim_end()
                ));
            }
        }
        i += 1;
    }

    let resolved_durability = match durability {
        Some(d) => d,
        None => {
            if state_dir.is_some() {
                DurabilityMode::WalFdatasyncGroupCommit
            } else {
                DurabilityMode::InMemory
            }
        }
    };

    if resolved_durability != DurabilityMode::InMemory && state_dir.is_none() {
        return Err(
            "--state-dir is required when --durability is `buffered` or `fdatasync`".into(),
        );
    }

    Ok(Some(CliArgs {
        listen,
        state_dir,
        blob_dir,
        addr_file,
        region,
        region_id,
        durability: resolved_durability,
        peers,
        remote_regions,
        blob_spill_threshold,
        max_connections,
    }))
}

fn run() -> Result<(), String> {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    let Some(cli) = parse_args(&raw_args)? else {
        print!("{}", usage());
        return Ok(());
    };

    let log = match (&cli.state_dir, cli.durability) {
        (Some(dir), mode) if mode != DurabilityMode::InMemory => Arc::new(
            LocalWalDataLog::open(dir, mode)
                .map_err(|e| format!("failed to open WAL in {}: {e}", dir.display()))?,
        ),
        _ => Arc::new(LocalWalDataLog::in_memory()),
    };

    let resolved_blob_dir = cli
        .blob_dir
        .or_else(|| cli.state_dir.as_ref().map(|d| d.join("blobs")));
    let blob_store: Arc<dyn BlobStore> = match resolved_blob_dir {
        Some(dir) => Arc::new(
            LocalDirStore::open(&dir)
                .map_err(|e| format!("failed to open blob store in {}: {e}", dir.display()))?,
        ),
        None => Arc::new(MemoryStore::new()),
    };

    let cfg = DataServiceConfig {
        region_name: cli.region,
        region_id: cli.region_id,
        blob_spill_threshold: cli.blob_spill_threshold,
        peers: cli.peers,
        remote_regions: cli.remote_regions,
        ..DataServiceConfig::default()
    };

    let service = Arc::new(
        DataService::open(cfg, log, blob_store, Arc::new(SystemClock::new()))
            .map_err(|e| format!("failed to initialize data service: {e}"))?,
    );

    let endpoint = ListenEndpoint::parse(&cli.listen)
        .map_err(|e| format!("invalid --listen endpoint: {e}"))?;
    let server = DataServer::bind(endpoint, service)
        .map_err(|e| format!("failed to bind listener: {e}"))?
        .with_max_connections(cli.max_connections);

    if let Some(ref addr_file) = cli.addr_file {
        server
            .write_addr_file(addr_file)
            .map_err(|e| format!("failed to write addr file {}: {e}", addr_file.display()))?;
    }

    let bound = server.bound_addr().to_string();
    println!("listening={bound}");
    println!("RVISOR_DATA_URL={bound}");
    let _ = io::stdout().flush();

    server
        .serve_forever()
        .map_err(|e| format!("data server exited with error: {e}"))
}

fn main() {
    if let Err(err) = run() {
        eprintln!("rvisor-infra-data: {err}");
        process::exit(1);
    }
}
