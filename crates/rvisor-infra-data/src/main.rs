#![forbid(unsafe_code)]

//! Standalone binary entry point for `rvisor-infra-data`. See [`usage`] for the flags.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
#[cfg(unix)]
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore, MemoryStore};
use rvisor_infra_data::service::DEFAULT_RAFT_MAX_SNAPSHOT_BYTES;
use rvisor_infra_data::{
    DEFAULT_BLOB_SPILL_THRESHOLD, DEFAULT_MAX_CONNECTIONS, DEFAULT_RAFT_COMPACT_BYTES, DataLog,
    DataRaftStateMachine, DataServer, DataService, DataServiceConfig, DurabilityMode,
    ListenEndpoint, LocalWalDataLog, RaftDataLog, SystemClock, write_addr_file,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, DEFAULT_ELECTION_TIMEOUT_MIN_MS, DEFAULT_LEASE_MARGIN_MS,
    MIN_LEASE_MARGIN_MS, NodeId, RaftConfig, RaftNode, WalDurability,
};

const PEER_ADDR_FILE_WAIT: Duration = Duration::from_secs(60);
const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(3_000);
/// Past the shutdown timeout, the final WAL flush gets this long before the process is cut off.
#[cfg(unix)]
const SHUTDOWN_HARD_SLACK: Duration = Duration::from_secs(1);

struct RaftPeer {
    id: NodeId,
    raft_addr: String,
    client_addr: Option<String>,
}

struct RaftArgs {
    node_id: NodeId,
    listen: String,
    addr_file: Option<PathBuf>,
    peers: Vec<RaftPeer>,
    lease_reads: bool,
    lease_margin_ms: u64,
}

struct CliArgs {
    listen: String,
    state_dir: Option<PathBuf>,
    blob_dir: Option<PathBuf>,
    addr_file: Option<PathBuf>,
    region: String,
    region_id: u32,
    durability: DurabilityMode,
    raft: Option<RaftArgs>,
    remote_regions: HashMap<String, String>,
    blob_spill_threshold: usize,
    max_connections: usize,
    shutdown_timeout: Duration,
    raft_compact_bytes: u64,
    raft_max_snapshot_bytes: u64,
}

fn usage() -> &'static str {
    "Usage: rvisor-infra-data [OPTIONS]\n\n\
     High-throughput binary RVDT v1 data primitives service.\n\n\
     Options:\n\
       --listen <addr|unix://path>      Client listen address (default: 127.0.0.1:0)\n\
       --state-dir <dir>                Persistent state directory (WAL, Raft log in <dir>/raft, blobs)\n\
       --blob-dir <dir>                 Blob spill directory (default: <state-dir>/blobs)\n\
       --addr-file <path>               Atomically write the bound client address once listening\n\
       --region <name>                  Local region name (default: local)\n\
       --region-id <u32>                Local numeric region ID (default: 1)\n\
       --durability <mode>              WAL mode: memory | buffered | fdatasync (default: fdatasync if --state-dir, else memory)\n\
       --remote-region <name=addr>      Remote regional leader endpoint (repeatable)\n\
       --blob-spill-threshold <bytes>   Large-value blob spill threshold in bytes (default: 65536)\n\
       --max-connections <count>        Maximum concurrent client connections (default: 1024)\n\
       --shutdown-timeout-ms <ms>       How long SIGTERM/SIGINT waits for connections to drain (default: 3000)\n\
       -h, --help                       Print this help message and exit\n\n\
     Raft replication (one regional group; every member lists every other member):\n\
       --node-id <u64>                  This node's Raft ID (>= 1); enables Raft mode\n\
       --raft-listen <host:port>        Raft peer listen address (default: 127.0.0.1:0)\n\
       --raft-addr-file <path>          Atomically write the bound Raft address once listening\n\
       --raft-peer <id>=<raft>[,<client>]  Another member (repeatable); <client> is returned in NotLeader redirects; either address may be @<path> to wait up to 60s for that member's --raft-addr-file / --addr-file\n\
       --raft-lease-reads               Serve linearizable leader reads via sound leader leases when active (default: enabled)\n\
       --no-raft-lease-reads            Disable leader leases and always pay a ReadIndex round per linearizable read\n\
       --raft-lease-margin-ms <ms>      Leader lease safety margin in ms (default: 30; must be in 2..120 with lease reads)\n\
       --raft-compact-bytes <bytes>     Automatic Raft log compaction threshold in applied bytes (default: 67108864; 0 disables)\n\
       --raft-max-snapshot-bytes <bytes>  Maximum snapshot size in bytes for automatic Raft compaction (default: 134217728; must be >= 1)\n\n\
     Each node deletes its own addr files at startup; a peer's file must not survive from an\n\
     earlier run (use a fresh directory per launch). Only the Raft address is needed to start.\n\
     In Raft mode every write is proposed to Raft whatever FLAG_DURABLE says, leader reads use the\n\
     sound leader lease (falling back to a ReadIndex round) unless FLAG_STALE_OK, and a follower\n\
     answers writes and non-stale reads with NotLeader carrying the leader's client address (empty\n\
     while no leader is known).\n\n\
     Shutdown: SIGTERM or SIGINT drains and exits 0. New requests are refused with Draining (not\n\
     applied; retry on another member), requests already running are answered, and the listener\n\
     is closed once the connections in its backlog are taken (a later connect is refused). A Raft\n\
     member transfers leadership to a caught-up voter (if leader and shutdown budget remains) and\n\
     stops its Raft node once none of its connections is executing a request. Each connection gets\n\
     a stream-0 Draining frame and is closed, and the WAL is synced. If connections are still open\n\
     after --shutdown-timeout-ms, the WAL is synced anyway and the exit status is 1; one second\n\
     later, or on a second signal, the process exits 1 at once without the final sync. Buffered\n\
     mode writes each record to the WAL file before acknowledging it, so no process exit loses an\n\
     acknowledged write; only a host crash before writeback does, which the final sync of a clean\n\
     stop rules out. A supervisor's grace before SIGKILL must exceed --shutdown-timeout-ms plus\n\
     one second for that sync.\n"
}

fn parse_raft_peer(spec: &str) -> Result<RaftPeer, String> {
    let bad = || format!("invalid --raft-peer `{spec}` (expected <id>=<raft>[,<client>])");
    let (id, addrs) = spec.split_once('=').ok_or_else(bad)?;
    let id = id.parse::<NodeId>().map_err(|_| bad())?;
    let (raft_addr, client_addr) = match addrs.split_once(',') {
        Some((r, c)) => (r, Some(c)),
        None => (addrs, None),
    };
    if id == 0 || raft_addr.is_empty() || client_addr.is_some_and(str::is_empty) {
        return Err(bad());
    }
    Ok(RaftPeer {
        id,
        raft_addr: raft_addr.to_owned(),
        client_addr: client_addr.map(str::to_owned),
    })
}

fn parse_args(args: &[String]) -> Result<Option<CliArgs>, String> {
    let mut listen = String::from("127.0.0.1:0");
    let mut state_dir: Option<PathBuf> = None;
    let mut blob_dir: Option<PathBuf> = None;
    let mut addr_file: Option<PathBuf> = None;
    let mut region = String::from("local");
    let mut region_id = 1u32;
    let mut durability: Option<DurabilityMode> = None;
    let mut node_id: Option<NodeId> = None;
    let mut raft_listen: Option<String> = None;
    let mut raft_addr_file: Option<PathBuf> = None;
    let mut raft_peers: Vec<RaftPeer> = Vec::new();
    let mut raft_lease_reads: Option<bool> = None;
    let mut raft_lease_margin_ms: Option<u64> = None;
    let mut remote_regions = HashMap::new();
    let mut blob_spill_threshold = DEFAULT_BLOB_SPILL_THRESHOLD;
    let mut max_connections = DEFAULT_MAX_CONNECTIONS;
    let mut shutdown_timeout = DEFAULT_SHUTDOWN_TIMEOUT;
    let mut raft_compact_bytes = DEFAULT_RAFT_COMPACT_BYTES;
    let mut raft_max_snapshot_bytes = DEFAULT_RAFT_MAX_SNAPSHOT_BYTES;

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
            "--node-id" => {
                let v = next_val()?;
                let id = v
                    .parse::<NodeId>()
                    .map_err(|_| format!("invalid --node-id `{v}`"))?;
                if id == 0 {
                    return Err("--node-id must be >= 1".into());
                }
                node_id = Some(id);
            }
            "--raft-listen" => raft_listen = Some(next_val()?),
            "--raft-addr-file" => raft_addr_file = Some(PathBuf::from(next_val()?)),
            "--raft-peer" => raft_peers.push(parse_raft_peer(&next_val()?)?),
            "--raft-lease-reads" => {
                if inline_val.is_some() {
                    return Err("--raft-lease-reads takes no value".into());
                }
                raft_lease_reads = Some(true);
            }
            "--no-raft-lease-reads" => {
                if inline_val.is_some() {
                    return Err("--no-raft-lease-reads takes no value".into());
                }
                raft_lease_reads = Some(false);
            }
            "--raft-lease-margin-ms" => {
                let v = next_val()?;
                let ms = v
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --raft-lease-margin-ms `{v}`"))?;
                raft_lease_margin_ms = Some(ms);
            }
            "--raft-compact-bytes" => {
                let v = next_val()?;
                raft_compact_bytes = v
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --raft-compact-bytes `{v}`"))?;
            }
            "--raft-max-snapshot-bytes" => {
                let v = next_val()?;
                raft_max_snapshot_bytes = v
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --raft-max-snapshot-bytes `{v}`"))?;
                if raft_max_snapshot_bytes == 0 {
                    return Err("--raft-max-snapshot-bytes must be >= 1".into());
                }
            }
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
            "--shutdown-timeout-ms" => {
                let v = next_val()?;
                shutdown_timeout = v
                    .parse::<u64>()
                    .map(Duration::from_millis)
                    .map_err(|_| format!("invalid --shutdown-timeout-ms `{v}`"))?;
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

    let raft = match node_id {
        Some(node_id) => {
            let mut seen = vec![node_id];
            for p in &raft_peers {
                if seen.contains(&p.id) {
                    return Err(format!("duplicate Raft node id {} in --raft-peer", p.id));
                }
                seen.push(p.id);
            }
            let lease_reads = raft_lease_reads.unwrap_or(true);
            let lease_margin_ms = raft_lease_margin_ms.unwrap_or(DEFAULT_LEASE_MARGIN_MS);
            if lease_reads
                && !(MIN_LEASE_MARGIN_MS..DEFAULT_ELECTION_TIMEOUT_MIN_MS)
                    .contains(&lease_margin_ms)
            {
                return Err(format!(
                    "--raft-lease-margin-ms must be in {MIN_LEASE_MARGIN_MS}..{DEFAULT_ELECTION_TIMEOUT_MIN_MS} when lease reads are enabled (got {lease_margin_ms})"
                ));
            }
            Some(RaftArgs {
                node_id,
                listen: raft_listen.unwrap_or_else(|| "127.0.0.1:0".into()),
                addr_file: raft_addr_file,
                peers: raft_peers,
                lease_reads,
                lease_margin_ms,
            })
        }
        None => {
            if raft_listen.is_some()
                || raft_addr_file.is_some()
                || !raft_peers.is_empty()
                || raft_lease_reads.is_some()
                || raft_lease_margin_ms.is_some()
            {
                return Err(
                    "--raft-listen, --raft-addr-file, --raft-peer, --raft-lease-reads, --no-raft-lease-reads and --raft-lease-margin-ms require --node-id"
                        .into(),
                );
            }
            None
        }
    };

    Ok(Some(CliArgs {
        listen,
        state_dir,
        blob_dir,
        addr_file,
        region,
        region_id,
        durability: resolved_durability,
        raft,
        remote_regions,
        blob_spill_threshold,
        max_connections,
        shutdown_timeout,
        raft_compact_bytes,
        raft_max_snapshot_bytes,
    }))
}

/// Resolve an address spec: a literal address, or `@<path>` naming an addr file that another
/// process writes atomically once it is listening.
fn resolve_addr_spec(spec: &str) -> Result<String, String> {
    let Some(path) = spec.strip_prefix('@') else {
        return Ok(spec.to_owned());
    };
    let deadline = Instant::now() + PEER_ADDR_FILE_WAIT;
    loop {
        if let Ok(s) = fs::read_to_string(Path::new(path)) {
            let s = s.trim();
            if !s.is_empty() {
                return Ok(s.to_owned());
            }
        }
        if Instant::now() >= deadline {
            return Err(format!("timed out waiting for addr file {path}"));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn to_socket_addr(spec: &str) -> Result<SocketAddr, String> {
    spec.to_socket_addrs()
        .map_err(|e| format!("invalid Raft address `{spec}`: {e}"))?
        .next()
        .ok_or_else(|| format!("Raft address `{spec}` resolved to nothing"))
}

/// Raft mode: the Raft listener is bound and published before peers are resolved, so members
/// started together on ephemeral ports can find each other through their addr files.
fn start_raft(
    cli: &CliArgs,
    raft: &RaftArgs,
) -> Result<Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>, String> {
    let bound = BoundRaftNode::<DataRaftStateMachine>::bind(to_socket_addr(&raft.listen)?)
        .map_err(|e| format!("failed to bind --raft-listen {}: {e}", raft.listen))?;
    if let Some(ref path) = raft.addr_file {
        write_addr_file(path, &bound.addr)
            .map_err(|e| format!("failed to write raft addr file {}: {e}", path.display()))?;
    }

    let mut members = vec![(raft.node_id, bound.addr)];
    for p in &raft.peers {
        members.push((p.id, to_socket_addr(&resolve_addr_spec(&p.raft_addr)?)?));
    }
    members.sort_unstable_by_key(|&(id, _)| id);
    let cluster = ClusterConfig::try_voters_only(members)
        .map_err(|e| format!("invalid Raft membership: {e}"))?;

    let durability = match cli.durability {
        DurabilityMode::InMemory => WalDurability::InMemory,
        DurabilityMode::WalBuffered => WalDurability::WriteOnly,
        DurabilityMode::WalFdatasyncGroupCommit => WalDurability::Fdatasync,
    };
    let raft_dir = match durability {
        WalDurability::InMemory => None,
        _ => cli.state_dir.as_ref().map(|d| d.join("raft")),
    };
    let mut cfg = RaftConfig::new(raft.node_id, cluster, durability, raft_dir);
    cfg.lease_reads = raft.lease_reads;
    cfg.lease_margin_ms = raft.lease_margin_ms;
    let node = RaftNode::spawn(
        cfg,
        DataRaftStateMachine::new(cli.region.clone(), cli.region_id),
        Some(bound),
    )
    .map_err(|e| format!("failed to start Raft node {}: {e}", raft.node_id))?;
    Ok(Arc::new(RaftDataLog::from_node(Arc::new(node))))
}

/// First SIGTERM or SIGINT sets `stop`; a second one finds it set and exits at once. A watchdog
/// exits once `limit` has passed since the first, whatever the drain is stuck on.
#[cfg(unix)]
fn stop_on_signals(stop: &Arc<AtomicBool>, limit: Duration) -> Result<(), String> {
    use signal_hook::consts::{SIGINT, SIGTERM};
    for sig in [SIGTERM, SIGINT] {
        signal_hook::flag::register_conditional_shutdown(sig, 1, Arc::clone(stop))
            .and_then(|_| signal_hook::flag::register(sig, Arc::clone(stop)))
            .map_err(|e| format!("failed to install the handler for signal {sig}: {e}"))?;
    }
    let stop = Arc::clone(stop);
    thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(100));
        }
        thread::sleep(limit);
        eprintln!("rvisor-infra-data: shutdown still running after {limit:?}, exiting");
        process::exit(1);
    });
    Ok(())
}

fn run() -> Result<(), String> {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    let Some(cli) = parse_args(&raw_args)? else {
        print!("{}", usage());
        return Ok(());
    };
    // Before anything is published: whoever learns the address may signal at once.
    let stop = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    stop_on_signals(&stop, cli.shutdown_timeout + SHUTDOWN_HARD_SLACK)?;
    // A peer waiting on `@<path>` must never read the address of a previous run.
    let raft_addr_file = cli.raft.as_ref().and_then(|r| r.addr_file.as_ref());
    for path in cli.addr_file.iter().chain(raft_addr_file) {
        match fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(format!(
                    "failed to remove stale addr file {}: {e}",
                    path.display()
                ));
            }
            _ => {}
        }
    }

    let raft_log = match cli.raft {
        Some(ref raft) => Some(start_raft(&cli, raft)?),
        None => None,
    };
    let log: Arc<dyn DataLog> = match (&raft_log, &cli.state_dir, cli.durability) {
        (Some(raft_log), _, _) => Arc::clone(raft_log) as Arc<dyn DataLog>,
        (None, Some(dir), mode) if mode != DurabilityMode::InMemory => Arc::new(
            LocalWalDataLog::open(dir, mode)
                .map_err(|e| format!("failed to open WAL in {}: {e}", dir.display()))?,
        ),
        _ => Arc::new(LocalWalDataLog::in_memory()),
    };

    let resolved_blob_dir = cli
        .blob_dir
        .clone()
        .or_else(|| cli.state_dir.as_ref().map(|d| d.join("blobs")));
    let blob_store: Arc<dyn BlobStore> = match resolved_blob_dir {
        Some(dir) => Arc::new(
            LocalDirStore::open(&dir)
                .map_err(|e| format!("failed to open blob store in {}: {e}", dir.display()))?,
        ),
        None => Arc::new(MemoryStore::new()),
    };

    let cfg = DataServiceConfig {
        region_name: cli.region.clone(),
        region_id: cli.region_id,
        blob_spill_threshold: cli.blob_spill_threshold,
        remote_regions: cli.remote_regions.clone(),
        raft_compact_bytes: cli.raft_compact_bytes,
        raft_max_snapshot_bytes: cli.raft_max_snapshot_bytes,
        ..DataServiceConfig::default()
    };

    let service = Arc::new(
        DataService::open(
            cfg,
            Arc::clone(&log),
            blob_store,
            Arc::new(SystemClock::new()),
        )
        .map_err(|e| format!("failed to initialize data service: {e}"))?,
    );

    let endpoint = ListenEndpoint::parse(&cli.listen)
        .map_err(|e| format!("invalid --listen endpoint: {e}"))?;
    let mut server = DataServer::bind(endpoint, service)
        .map_err(|e| format!("failed to bind listener: {e}"))?
        .with_max_connections(cli.max_connections)
        .with_shutdown_timeout(cli.shutdown_timeout);
    if let Some(raft_log) = &raft_log {
        server = server.with_raft_shutdown(Arc::clone(raft_log));
    }

    if let Some(ref addr_file) = cli.addr_file {
        server
            .write_addr_file(addr_file)
            .map_err(|e| format!("failed to write addr file {}: {e}", addr_file.display()))?;
    }

    let bound = server.bound_addr().to_string();
    if let (Some(raft_log), Some(raft)) = (&raft_log, &cli.raft) {
        raft_log.set_peer_addr(raft.node_id, bound.clone());
        for p in &raft.peers {
            let Some(spec) = p.client_addr.clone() else {
                continue;
            };
            let (raft_log, id) = (Arc::clone(raft_log), p.id);
            thread::spawn(move || match resolve_addr_spec(&spec) {
                Ok(addr) => raft_log.set_peer_addr(id, addr),
                Err(e) => eprintln!(
                    "rvisor-infra-data: redirects to Raft node {id} carry no address: {e}"
                ),
            });
        }
    }

    println!("listening={bound}");
    println!("RVISOR_DATA_URL={bound}");
    let _ = io::stdout().flush();

    let served = server.serve_until(stop);
    if let Some(raft_log) = &raft_log {
        raft_log.shutdown();
    }
    let flushed = log.flush();
    served.map_err(|e| format!("shutdown was not clean: {e}"))?;
    flushed.map_err(|e| format!("failed to flush the WAL at shutdown: {e}"))
}

fn main() {
    if let Err(err) = run() {
        eprintln!("rvisor-infra-data: {err}");
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Option<CliArgs>, String> {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        parse_args(&owned)
    }

    #[test]
    fn raft_lease_flags_default_and_validation() {
        let cli = parse(&["--node-id", "1"])
            .expect("default raft args")
            .unwrap();
        let raft = cli.raft.expect("raft config");
        assert!(raft.lease_reads);
        assert_eq!(raft.lease_margin_ms, DEFAULT_LEASE_MARGIN_MS);

        let cli = parse(&["--node-id", "1", "--no-raft-lease-reads"])
            .expect("disable lease reads")
            .unwrap();
        assert!(!cli.raft.unwrap().lease_reads);

        let cli = parse(&[
            "--node-id",
            "1",
            "--raft-lease-reads",
            "--raft-lease-margin-ms",
            "20",
        ])
        .expect("explicit lease margin")
        .unwrap();
        let raft = cli.raft.unwrap();
        assert!(raft.lease_reads);
        assert_eq!(raft.lease_margin_ms, 20);

        // Margin below MIN_LEASE_MARGIN_MS or >= DEFAULT_ELECTION_TIMEOUT_MIN_MS is rejected.
        assert!(parse(&["--node-id", "1", "--raft-lease-margin-ms", "1"]).is_err());
        assert!(
            parse(&[
                "--node-id",
                "1",
                "--raft-lease-margin-ms",
                &DEFAULT_ELECTION_TIMEOUT_MIN_MS.to_string(),
            ])
            .is_err()
        );
        // Raft lease flags require --node-id.
        assert!(parse(&["--no-raft-lease-reads"]).is_err());
        assert!(parse(&["--raft-lease-margin-ms", "30"]).is_err());
    }

    #[test]
    fn parse_args_raft_compact_bytes() {
        let def = parse(&[]).unwrap().unwrap();
        assert_eq!(def.raft_compact_bytes, DEFAULT_RAFT_COMPACT_BYTES);

        let disabled = parse(&["--raft-compact-bytes", "0"]).unwrap().unwrap();
        assert_eq!(disabled.raft_compact_bytes, 0);

        let custom = parse(&["--raft-compact-bytes=1048576"]).unwrap().unwrap();
        assert_eq!(custom.raft_compact_bytes, 1_048_576);

        let bad = parse(&["--raft-compact-bytes", "not-a-number"]);
        assert!(bad.is_err());
    }

    #[test]
    fn parse_args_raft_max_snapshot_bytes() {
        let def = parse(&[]).unwrap().unwrap();
        assert_eq!(def.raft_max_snapshot_bytes, DEFAULT_RAFT_MAX_SNAPSHOT_BYTES);

        let custom = parse(&["--raft-max-snapshot-bytes", "268435456"])
            .unwrap()
            .unwrap();
        assert_eq!(custom.raft_max_snapshot_bytes, 256 * 1024 * 1024);

        let inline = parse(&["--raft-max-snapshot-bytes=4194304"])
            .unwrap()
            .unwrap();
        assert_eq!(inline.raft_max_snapshot_bytes, 4 * 1024 * 1024);

        let zero = parse(&["--raft-max-snapshot-bytes", "0"]);
        assert!(zero.is_err());

        let bad = parse(&["--raft-max-snapshot-bytes", "not-a-number"]);
        assert!(bad.is_err());
    }
}
