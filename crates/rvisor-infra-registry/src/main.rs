#![forbid(unsafe_code)]

//! Runnable HTTP/1.1 daemon for `rvisor-infra-registry`.

use std::env;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use rvisor_blob::{BlobStore, FamilyArenaStore, LocalDirStore};
use rvisor_infra_registry::{
    CompositeLiveRootSource, DataServiceLiveRootSource, FamilyCollector, FamilyRegistry,
    GarbageCollector, GcConfig, InMemoryLiveRootSource, InMemoryVolumeRootSource, LiveRootSource,
    LogClientLiveRootSource, ManifestRegistry, RegistryHttpServer, SystemClock, VolumeRootSource,
    VolumeServiceRootSource,
};

struct CliArgs {
    listen: String,
    blob_dir: PathBuf,
    family_arena_dir: Option<PathBuf>,
    state_dir: PathBuf,
    addr_file: Option<PathBuf>,
    log_addrs: Vec<String>,
    data_addrs: Vec<String>,
    max_data_roots: usize,
    volume_addrs: Vec<String>,
    max_volume_roots: usize,
    gc_config: GcConfig,
}

const DEFAULT_FAMILY_DEAD_SHARE_THRESHOLD: f64 = 0.20;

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
    let arena_dir = args
        .family_arena_dir
        .clone()
        .unwrap_or_else(|| args.blob_dir.clone());
    let arena = Arc::new(FamilyArenaStore::open(&arena_dir).map_err(|e| e.to_string())?);
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(&args.state_dir, clock.clone())
            .map_err(|e| e.to_string())?,
    );
    let families = Arc::new(
        FamilyRegistry::open_or_create(&args.state_dir, clock.clone())
            .map_err(|e| e.to_string())?
            .with_root_stores(Arc::clone(&store) as Arc<dyn BlobStore>, Arc::clone(&arena)),
    );
    let mut sources: Vec<Arc<dyn LiveRootSource>> = Vec::new();
    if !args.log_addrs.is_empty() {
        sources.push(Arc::new(LogClientLiveRootSource::new(
            args.log_addrs,
            LogClientLiveRootSource::DEFAULT_TIMEOUT,
        )));
    }
    if !args.data_addrs.is_empty() {
        sources.push(Arc::new(DataServiceLiveRootSource::with_max_total(
            args.data_addrs,
            DataServiceLiveRootSource::DEFAULT_TIMEOUT,
            args.max_data_roots,
        )));
    }
    let live_roots: Arc<dyn LiveRootSource> = match sources.len() {
        0 => Arc::new(InMemoryLiveRootSource::new()),
        1 => sources.pop().expect("len == 1"),
        _ => Arc::new(CompositeLiveRootSource::new(sources)),
    };
    let volume_roots: Arc<dyn VolumeRootSource> = if args.volume_addrs.is_empty() {
        Arc::new(InMemoryVolumeRootSource::new())
    } else {
        Arc::new(VolumeServiceRootSource::with_max_total(
            args.volume_addrs,
            VolumeServiceRootSource::DEFAULT_TIMEOUT,
            args.max_volume_roots,
        ))
    };

    let gc = Arc::new(
        GarbageCollector::new(
            args.gc_config.clone(),
            Arc::clone(&registry),
            Arc::clone(&store) as Arc<dyn BlobStore>,
            Arc::clone(&live_roots),
            Arc::clone(&volume_roots),
            clock.clone(),
        )
        .map_err(|e| e.to_string())?
        .with_family_registry(Arc::clone(&families), Arc::clone(&arena)),
    );

    let family_collector = Arc::new(
        FamilyCollector::new(
            Arc::clone(&families),
            arena,
            clock,
            args.gc_config.grace_period_g_ms,
            DEFAULT_FAMILY_DEAD_SHARE_THRESHOLD,
        )
        .map_err(|e| e.to_string())?
        .with_live_roots(live_roots)
        .with_volume_roots(volume_roots)
        .with_shared_store(store),
    );

    let server = RegistryHttpServer::bind(&args.listen, registry, gc)
        .map_err(|e| e.to_string())?
        .with_families(families, family_collector);
    let bound = server.local_addr().map_err(|e| e.to_string())?;

    if let Some(addr_file) = &args.addr_file {
        server
            .write_addr_file(addr_file)
            .map_err(|e| e.to_string())?;
    }

    println!("listening={bound}");
    let _ = std::io::stdout().flush();
    eprintln!("rvisor-infra-registry listening on {bound}");
    server.serve_forever().map_err(|e| e.to_string())
}

fn parse_args(mut iter: impl Iterator<Item = String>) -> Result<CliArgs, String> {
    let mut listen: Option<String> = None;
    let mut blob_dir: Option<PathBuf> = None;
    let mut family_arena_dir: Option<PathBuf> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut addr_file: Option<PathBuf> = None;
    let mut log_addrs: Vec<String> = Vec::new();
    let mut data_addrs: Vec<String> = Vec::new();
    let mut max_data_roots: usize = DataServiceLiveRootSource::DEFAULT_MAX_TOTAL;
    let mut volume_addrs: Vec<String> = Vec::new();
    let mut max_volume_roots: usize = VolumeServiceRootSource::DEFAULT_MAX_TOTAL;
    let mut max_volume_roots_set = false;
    let mut gc_config = GcConfig::default();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--listen" => listen = Some(next_value(&mut iter, "--listen")?),
            "--blob-dir" => blob_dir = Some(PathBuf::from(next_value(&mut iter, "--blob-dir")?)),
            "--family-arena-dir" => {
                family_arena_dir = Some(PathBuf::from(next_value(&mut iter, "--family-arena-dir")?))
            }
            "--state-dir" => state_dir = Some(PathBuf::from(next_value(&mut iter, "--state-dir")?)),
            "--addr-file" => addr_file = Some(PathBuf::from(next_value(&mut iter, "--addr-file")?)),
            "--log-addr" => log_addrs.push(next_value(&mut iter, "--log-addr")?),
            "--data-addr" => data_addrs.push(next_value(&mut iter, "--data-addr")?),
            "--max-data-roots" => {
                let raw = next_value(&mut iter, "--max-data-roots")?;
                max_data_roots = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid usize for --max-data-roots: {raw}"))?;
                if max_data_roots == 0 {
                    return Err("--max-data-roots must be >= 1".to_owned());
                }
            }
            "--volume-addr" => {
                let addr = next_value(&mut iter, "--volume-addr")?;
                if addr.is_empty() || addr.trim() != addr {
                    return Err(
                        "--volume-addr must not be empty or contain leading/trailing whitespace"
                            .to_owned(),
                    );
                }
                volume_addrs.push(addr);
            }
            "--max-volume-roots" => {
                let raw = next_value(&mut iter, "--max-volume-roots")?;
                max_volume_roots = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid usize for --max-volume-roots: {raw}"))?;
                if max_volume_roots == 0 {
                    return Err("--max-volume-roots must be >= 1".to_owned());
                }
                max_volume_roots_set = true;
            }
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
    if max_volume_roots_set && volume_addrs.is_empty() {
        return Err("--max-volume-roots requires at least one --volume-addr".to_owned());
    }

    Ok(CliArgs {
        listen,
        blob_dir,
        family_arena_dir,
        state_dir,
        addr_file,
        log_addrs,
        data_addrs,
        max_data_roots,
        volume_addrs,
        max_volume_roots,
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
         \x20 --family-arena-dir <dir>         Optional family arena root (default: --blob-dir)\n\
         \x20 --state-dir <dir>                Durable registry state directory\n\
         \x20 --addr-file <path>               Atomically write bound host:port after bind\n\
         \x20 --log-addr <host:port>           Query live job roots from rvisor-infra-log (repeatable)\n\
         \x20 --data-addr <host:port>          Query spilled blob roots from rvisor-infra-data (repeatable)\n\
         \x20 --max-data-roots <usize>         Per-member spilled root cap (default: {})\n\
         \x20 --volume-addr <addr>             Query live volume GC roots from rvisor-infra-volume (<host:port|unix:///path>, repeatable; volume servers must share --blob-dir / object store with registry)\n\
         \x20 --max-volume-roots <usize>       Aggregate volume GC root cap across all --volume-addr servers (default: {})\n\
         \x20 --freshness-ms <u64>             GC freshness window F in ms (default: 900000)\n\
         \x20 --max-commit-ms <u64>            GC max commit time in ms (default: 300000)\n\
         \x20 --clock-slack-ms <u64>           GC clock slack in ms (default: 60000)\n\
         \x20 --grace-ms <u64>                 GC grace period G in ms (default: 1800000)\n\
         \x20 --abort-on-missing-index <bool>  Abort sweep on missing index blob (default: true)",
        DataServiceLiveRootSource::DEFAULT_MAX_TOTAL,
        VolumeServiceRootSource::DEFAULT_MAX_TOTAL,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<CliArgs, String> {
        parse_args(args.iter().map(|s| (*s).to_owned()))
    }

    #[test]
    fn parse_volume_addr_repeatable_and_max_volume_roots() {
        let parsed = parse(&[
            "--blob-dir",
            "/tmp/blobs",
            "--state-dir",
            "/tmp/state",
            "--volume-addr",
            "127.0.0.1:7001",
            "--volume-addr",
            "unix:///tmp/vol.sock",
            "--max-volume-roots",
            "1234",
        ])
        .unwrap();
        assert_eq!(
            parsed.volume_addrs,
            vec!["127.0.0.1:7001", "unix:///tmp/vol.sock"]
        );
        assert_eq!(parsed.max_volume_roots, 1234);
    }

    #[test]
    fn parse_volume_defaults_and_rejects_invalid() {
        let defaults = parse(&["--blob-dir", "/tmp/b", "--state-dir", "/tmp/s"]).unwrap();
        assert!(defaults.volume_addrs.is_empty());
        assert_eq!(
            defaults.max_volume_roots,
            VolumeServiceRootSource::DEFAULT_MAX_TOTAL
        );

        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--max-volume-roots",
                "0",
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--max-volume-roots",
                "not-a-number",
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--volume-addr",
                "   ",
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--volume-addr",
                " 127.0.0.1:7001",
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--volume-addr",
                "127.0.0.1:7001 ",
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--max-volume-roots",
                "128",
            ])
            .is_err()
        );
    }
}
