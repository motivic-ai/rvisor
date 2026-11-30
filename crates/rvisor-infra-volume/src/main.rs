#![forbid(unsafe_code)]

//! Runnable shared volume metadata service binary (`rvisor-infra-volume`).

use std::env;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use rvisor_blob::LocalDirStore;
use rvisor_infra_volume::{
    ListenEndpoint, LocalWalVolumeLog, SystemClock, VolumeServer, VolumeService,
    VolumeServiceConfig,
};
use rvisor_protocol::BINARY_VERSION_TAG;

struct CliArgs {
    listen: String,
    blob_dir: PathBuf,
    state_dir: PathBuf,
    addr_file: Option<PathBuf>,
    recall_silence_ms: u64,
    leader_grace_ms: u64,
}

fn print_usage() {
    eprintln!(
        "Usage: rvisor-infra-volume --blob-dir <dir> --state-dir <dir> [--listen <host:port|unix:///path>] [--addr-file <path>] [--recall-silence-ms <ms>] [--leader-grace-ms <ms>] [-V|--version] [-h|--help]"
    );
}

fn parse_args(args: &[String]) -> Result<CliArgs, String> {
    let mut listen: Option<String> = None;
    let mut blob_dir: Option<PathBuf> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut addr_file: Option<PathBuf> = None;
    let defaults = VolumeServiceConfig::default();
    let mut recall_silence_ms = defaults.recall_silence_ms;
    let mut leader_grace_ms = defaults.leader_grace_ms;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-V" | "--version" => {
                println!("rvisor-infra-volume {BINARY_VERSION_TAG}");
                std::process::exit(0);
            }
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            "--listen" => {
                i += 1;
                let val = args.get(i).ok_or("--listen requires a value")?;
                listen = Some(val.clone());
            }
            "--blob-dir" => {
                i += 1;
                let val = args.get(i).ok_or("--blob-dir requires a path")?;
                blob_dir = Some(PathBuf::from(val));
            }
            "--state-dir" => {
                i += 1;
                let val = args.get(i).ok_or("--state-dir requires a path")?;
                state_dir = Some(PathBuf::from(val));
            }
            "--addr-file" => {
                i += 1;
                let val = args.get(i).ok_or("--addr-file requires a path")?;
                addr_file = Some(PathBuf::from(val));
            }
            "--recall-silence-ms" => {
                i += 1;
                let val = args.get(i).ok_or("--recall-silence-ms requires a number")?;
                recall_silence_ms = val
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --recall-silence-ms value: {val}"))?;
            }
            "--leader-grace-ms" => {
                i += 1;
                let val = args.get(i).ok_or("--leader-grace-ms requires a number")?;
                leader_grace_ms = val
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --leader-grace-ms value: {val}"))?;
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
        i += 1;
    }

    Ok(CliArgs {
        listen: listen.unwrap_or_else(|| "127.0.0.1:0".into()),
        blob_dir: blob_dir.ok_or("missing required --blob-dir <dir>")?,
        state_dir: state_dir.ok_or("missing required --state-dir <dir>")?,
        addr_file,
        recall_silence_ms,
        leader_grace_ms,
    })
}

fn run() -> Result<(), String> {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    let cli = parse_args(&raw_args)?;

    let store = Arc::new(
        LocalDirStore::open(&cli.blob_dir)
            .map_err(|e| format!("failed to open blob dir {}: {e}", cli.blob_dir.display()))?,
    );
    let log = Arc::new(
        LocalWalVolumeLog::open(&cli.state_dir)
            .map_err(|e| format!("failed to open state dir {}: {e}", cli.state_dir.display()))?,
    );

    let cfg = VolumeServiceConfig {
        recall_silence_ms: cli.recall_silence_ms,
        leader_grace_ms: cli.leader_grace_ms,
        ..VolumeServiceConfig::default()
    };

    let service = Arc::new(
        VolumeService::open(store, log, Arc::new(SystemClock), None, cfg)
            .map_err(|e| format!("failed to initialize volume service: {e}"))?,
    );

    let endpoint = ListenEndpoint::parse(&cli.listen)
        .map_err(|e| format!("invalid --listen endpoint: {e}"))?;
    let server = VolumeServer::bind(endpoint, service)
        .map_err(|e| format!("failed to bind listener: {e}"))?;

    if let Some(addr_file) = &cli.addr_file {
        server
            .write_addr_file(addr_file)
            .map_err(|e| format!("failed to write addr file {}: {e}", addr_file.display()))?;
    }

    println!("listening={}", server.bound_addr());
    let _ = std::io::stdout().flush();

    server
        .serve_forever()
        .map_err(|e| format!("volume server exited with error: {e}"))
}

fn main() {
    if let Err(err) = run() {
        eprintln!("rvisor-infra-volume: {err}");
        print_usage();
        std::process::exit(1);
    }
}
