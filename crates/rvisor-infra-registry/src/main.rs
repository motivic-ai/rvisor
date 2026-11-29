#![forbid(unsafe_code)]

//! Runnable HTTP/1.1 daemon for `rvisor-infra-registry`.

use std::env;
use std::path::PathBuf;
use std::sync::Arc;

use rvisor_blob::LocalDirStore;
use rvisor_infra_registry::{
    GarbageCollector, GcConfig, InMemoryLiveRootSource, InMemoryVolumeRootSource, ManifestRegistry,
    RegistryHttpServer, SystemClock,
};

struct CliArgs {
    listen: String,
    blob_dir: PathBuf,
    state_dir: PathBuf,
    addr_file: Option<PathBuf>,
    gc_config: GcConfig,
}

fn main() {
    let args = match parse_args(env::args().skip(1)) {
        Ok(args) => args,
        Err(msg) => {
            eprintln!("rvisor-infra-registry: {msg}");
            print_usage();
            std::process::exit(2);
        }
    };

    if let Err(err) = run(args) {
        eprintln!("rvisor-infra-registry error: {err}");
        std::process::exit(1);
    }
}

fn run(args: CliArgs) -> Result<(), String> {
    args.gc_config.validate().map_err(|e| e.to_string())?;

    let clock = Arc::new(SystemClock);
    let store = Arc::new(LocalDirStore::open(&args.blob_dir).map_err(|e| e.to_string())?);
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(&args.state_dir, clock.clone())
            .map_err(|e| e.to_string())?,
    );
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::new());

    let gc = Arc::new(
        GarbageCollector::new(
            args.gc_config,
            Arc::clone(&registry),
            store,
            live_roots,
            volume_roots,
            clock,
        )
        .map_err(|e| e.to_string())?,
    );

    let server = RegistryHttpServer::bind(&args.listen, registry, gc).map_err(|e| e.to_string())?;
    let bound = server.local_addr().map_err(|e| e.to_string())?;

    if let Some(addr_file) = &args.addr_file {
        server
            .write_addr_file(addr_file)
            .map_err(|e| e.to_string())?;
    }

    eprintln!("rvisor-infra-registry listening on {bound}");
    server.serve_forever().map_err(|e| e.to_string())
}

fn parse_args(mut iter: impl Iterator<Item = String>) -> Result<CliArgs, String> {
    let mut listen: Option<String> = None;
    let mut blob_dir: Option<PathBuf> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut addr_file: Option<PathBuf> = None;
    let mut gc_config = GcConfig::default();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--listen" => listen = Some(next_value(&mut iter, "--listen")?),
            "--blob-dir" => blob_dir = Some(PathBuf::from(next_value(&mut iter, "--blob-dir")?)),
            "--state-dir" => state_dir = Some(PathBuf::from(next_value(&mut iter, "--state-dir")?)),
            "--addr-file" => addr_file = Some(PathBuf::from(next_value(&mut iter, "--addr-file")?)),
            "--freshness-ms" => {
                gc_config.freshness_window_f_ms = parse_u64(&mut iter, "--freshness-ms")?;
            }
            "--max-commit-ms" => {
                gc_config.max_commit_time_ms = parse_u64(&mut iter, "--max-commit-ms")?;
            }
            "--clock-slack-ms" => {
                gc_config.clock_slack_ms = parse_u64(&mut iter, "--clock-slack-ms")?;
            }
            "--grace-ms" => {
                gc_config.grace_period_g_ms = parse_u64(&mut iter, "--grace-ms")?;
            }
            "--abort-on-missing-index" => {
                let raw = next_value(&mut iter, "--abort-on-missing-index")?;
                gc_config.abort_on_missing_index = raw
                    .parse::<bool>()
                    .map_err(|_| format!("invalid boolean for --abort-on-missing-index: {raw}"))?;
            }
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let listen = listen.unwrap_or_else(|| "127.0.0.1:0".into());
    let blob_dir = blob_dir.ok_or_else(|| "missing required --blob-dir <dir>".to_owned())?;
    let state_dir = state_dir.ok_or_else(|| "missing required --state-dir <dir>".to_owned())?;

    Ok(CliArgs {
        listen,
        blob_dir,
        state_dir,
        addr_file,
        gc_config,
    })
}

fn next_value(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    iter.next()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_u64(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<u64, String> {
    let raw = next_value(iter, flag)?;
    raw.parse::<u64>()
        .map_err(|_| format!("invalid u64 for {flag}: {raw}"))
}

fn print_usage() {
    eprintln!(
        "Usage: rvisor-infra-registry --listen <host:port> --blob-dir <dir> --state-dir <dir> [options]\n\n\
         Options:\n\
         \x20 --listen <host:port>             Address to bind (default: 127.0.0.1:0)\n\
         \x20 --blob-dir <dir>                 Local blob store directory\n\
         \x20 --state-dir <dir>                Durable registry state directory\n\
         \x20 --addr-file <path>               Atomically write bound host:port after bind\n\
         \x20 --freshness-ms <u64>             GC freshness window F in ms (default: 900000)\n\
         \x20 --max-commit-ms <u64>            GC max commit time in ms (default: 300000)\n\
         \x20 --clock-slack-ms <u64>           GC clock slack in ms (default: 60000)\n\
         \x20 --grace-ms <u64>                 GC grace period G in ms (default: 1800000)\n\
         \x20 --abort-on-missing-index <bool>  Abort sweep on missing index blob (default: true)"
    );
}
