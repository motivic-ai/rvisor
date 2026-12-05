#![forbid(unsafe_code)]

//! Standalone binary entry point for `rvisor-infra-data`. See [`usage`] for the flags.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::AtomicBool;
#[cfg(unix)]
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore, MemoryStore};
use rvisor_common::cli::{format_version, lexopt};
use rvisor_infra_data::service::DEFAULT_RAFT_MAX_SNAPSHOT_BYTES;
use rvisor_infra_data::{
    DEFAULT_BLOB_SPILL_THRESHOLD, DEFAULT_DATA_CLIENT_ROLES, DEFAULT_DATA_SVID_SHARD,
    DEFAULT_MAX_CONNECTIONS, DEFAULT_RAFT_COMPACT_BYTES, DEFAULT_SVID_RELOAD_INTERVAL_MS,
    DEFAULT_TLS_SERVER_NAME, DataLog, DataNodeMtlsConfig, DataRaftStateMachine, DataServer,
    DataService, DataServiceConfig, DurabilityMode, KeyRing, ListenEndpoint, LocalWalDataLog,
    RaftDataLog, SystemClock, parse_svid_role_list, parse_tls_server_name, write_addr_file,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, DEFAULT_ELECTION_TIMEOUT_MIN_MS, DEFAULT_LEASE_MARGIN_MS,
    MIN_LEASE_MARGIN_MS, NodeId, RaftConfig, RaftNode, WalDurability,
};
use rvisor_infra_svid::{DataGrantVerifier, SvidRoleKind, parse_data_grant_key_file};
#[cfg(unix)]
use rvisor_infra_svid::{
    PemReloadOutcome, PemReloadTrigger, PemSvidReloadHandle, PemSvidReloader, spawn_pem_reloader,
};
use rvisor_protocol::BINARY_VERSION_TAG;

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

struct TlsArgs {
    cert_path: PathBuf,
    key_path: PathBuf,
    trust_bundle_path: PathBuf,
    trust_domain: String,
    region: String,
    shard: String,
    server_name: String,
    client_roles: Vec<SvidRoleKind>,
    #[cfg_attr(not(unix), allow(dead_code))]
    reload_interval_ms: u64,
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
    tls: Option<TlsArgs>,
    grant_keys: Option<PathBuf>,
    encryption_key_file: Option<PathBuf>,
    remote_regions: HashMap<String, String>,
    blob_spill_threshold: usize,
    max_connections: usize,
    shutdown_timeout: Duration,
    raft_compact_bytes: u64,
    raft_max_snapshot_bytes: u64,
}

enum CliParseOutcome {
    Help,
    Version,
    Run(Box<CliArgs>),
}

fn usage() -> &'static str {
    "Usage: rvisor-infra-data [OPTIONS]\n\n\
     High-throughput binary RVDT v2 data primitives service.\n\n\
     Options:\n\
       --listen <addr|unix://path>      Client listen address (default: 127.0.0.1:0)\n\
       --state-dir <dir>                Persistent state directory (WAL, Raft log in <dir>/raft, blobs)\n\
       --blob-dir <dir>                 Blob spill directory (default: <state-dir>/blobs)\n\
       --addr-file <path>               Atomically write the bound client address once listening\n\
       --region <name>                  Local region name (default: local)\n\
       --region-id <u32>                Local numeric region ID (default: 1)\n\
       --durability <mode>              WAL mode: memory | buffered | fdatasync (default: fdatasync if --state-dir, else memory in standalone mode; Raft mode requires --state-dir or explicit --durability memory)\n\
       --remote-region <name=addr>      Remote regional leader endpoint (repeatable)\n\
       --blob-spill-threshold <bytes>   Large-value blob spill threshold in bytes (default: 65536)\n\
       --encryption-key-file <path>     Master AES-256-GCM key ring file (mode 0600 or stricter) enabling OBJ_FLAG_ENCRYPTED dicts; reloaded on Unix SIGHUP\n\
       --max-connections <count>        Maximum concurrent client connections (default: 1024)\n\
       --shutdown-timeout-ms <ms>       How long SIGTERM/SIGINT waits for connections to drain (default: 3000)\n\
       -V, --version                    Print version and exit\n\
       -h, --help                       Print this help message and exit\n\n\
     Raft replication (one regional group; every member lists every other member):\n\
       --raft-node-id <u64>             This node's Raft ID (>= 1); enables Raft mode (alias: --node-id); requires --state-dir or explicit --durability memory\n\
       --raft-listen <host:port>        Raft peer listen address (default: 127.0.0.1:0)\n\
       --raft-addr-file <path>          Atomically write the bound Raft address once listening\n\
       --raft-peer <id>=<raft>[,<client>]  Another member (repeatable); <client> is returned in NotLeader redirects; either address may be @<path> to wait up to 60s for that member's --raft-addr-file / --addr-file\n\
       --raft-lease-reads               Serve linearizable leader reads via sound leader leases when active (default: enabled)\n\
       --no-raft-lease-reads            Disable leader leases and always pay a ReadIndex round per linearizable read\n\
       --raft-lease-margin-ms <ms>      Leader lease safety margin in ms (default: 30; must be in 2..120 with lease reads)\n\
       --raft-compact-bytes <bytes>     Automatic Raft log compaction threshold in applied bytes (default: 67108864; 0 disables)\n\
       --raft-max-snapshot-bytes <bytes>  Maximum snapshot size in bytes for automatic Raft compaction (default: 134217728; must be >= 1)\n\n\
     mTLS 1.3 (rvisor-infra-svid; enables mTLS on client RVDT, Raft peer, and --remote-region transports):\n\
       --tls-cert <pem>                 Leaf X.509-SVID + intermediate chain PEM file\n\
       --tls-key <pem>                  PKCS#8 Ed25519 private key PEM file matching --tls-cert\n\
       --tls-trust-bundle <pem>         CA trust anchor bundle PEM file\n\
       --tls-trust-domain <domain>      Expected SPIFFE trust domain\n\
       --tls-region <region>            Expected SPIFFE region for Raft peers (default: --region)\n\
       --tls-shard <shard>              Expected SPIFFE log shard segment (default: data)\n\
       --tls-server-name <sni>          TLS SNI server name for outbound peer links (default: rvisor-data.internal)\n\
       --tls-client-roles <csv>         Comma-separated allowed RVDT client roles (default: worker,switch,edge,api,scheduler,log,membership,autoscaler)\n\
       --tls-reload-interval-ms <ms>    On-disk SVID PEM hot-reload poll interval in ms (default: 5000, 0 disables; Unix only, where SIGHUP also triggers immediate reload)\n\
       --data-grant-keys <file>         Keys that sign job grants, one `<kid>:<64 hex>` line each; a worker peer then needs a grant naming audience `<trust domain>/<shard>` (requires --tls-*)\n\n\
     Certificate rotation (Unix only): while --tls-* is enabled, --tls-cert, --tls-key, and\n\
     --tls-trust-bundle are reloaded from disk on --tls-reload-interval-ms (unless 0) and on\n\
     SIGHUP without dropping connections or restarting listeners. Invalid, mismatched, or\n\
     wrong-role/region/shard replacement files are rejected and the previously active credentials\n\
     stay in service.\n\n\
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

fn is_unix_endpoint(spec: &str) -> bool {
    spec.starts_with("unix://")
        || spec.starts_with("unix:")
        || spec.starts_with('/')
        || spec.starts_with("./")
}

fn parse_args(args: &[String]) -> Result<CliParseOutcome, String> {
    use lexopt::prelude::*;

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
    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut tls_trust_bundle: Option<PathBuf> = None;
    let mut tls_trust_domain: Option<String> = None;
    let mut tls_region: Option<String> = None;
    let mut tls_shard: Option<String> = None;
    let mut tls_server_name: Option<String> = None;
    let mut tls_client_roles: Option<String> = None;
    let mut grant_keys: Option<PathBuf> = None;
    let mut encryption_key_file: Option<PathBuf> = None;
    let mut tls_reload_interval_ms: Option<u64> = None;
    let mut remote_regions = HashMap::new();
    let mut blob_spill_threshold = DEFAULT_BLOB_SPILL_THRESHOLD;
    let mut max_connections = DEFAULT_MAX_CONNECTIONS;
    let mut shutdown_timeout = DEFAULT_SHUTDOWN_TIMEOUT;
    let mut raft_compact_bytes = DEFAULT_RAFT_COMPACT_BYTES;
    let mut raft_max_snapshot_bytes = DEFAULT_RAFT_MAX_SNAPSHOT_BYTES;

    let mut parser = lexopt::Parser::from_args(args);
    let next_val = |parser: &mut lexopt::Parser| -> Result<String, String> {
        parser
            .value()
            .map_err(|e| e.to_string())?
            .string()
            .map_err(|e| e.to_string())
    };

    while let Some(arg) = parser.next().map_err(|e| e.to_string())? {
        match arg {
            Short('h') | Long("help") => return Ok(CliParseOutcome::Help),
            Short('V') | Long("version") => return Ok(CliParseOutcome::Version),
            Long("listen") => listen = next_val(&mut parser)?,
            Long("state-dir") => state_dir = Some(PathBuf::from(next_val(&mut parser)?)),
            Long("blob-dir") => blob_dir = Some(PathBuf::from(next_val(&mut parser)?)),
            Long("addr-file") => addr_file = Some(PathBuf::from(next_val(&mut parser)?)),
            Long("region") => region = next_val(&mut parser)?,
            Long("region-id") => {
                let v = next_val(&mut parser)?;
                region_id = v
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --region-id `{v}`"))?;
            }
            Long("durability") => {
                let v = next_val(&mut parser)?;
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
            Long(flag @ ("raft-node-id" | "node-id")) => {
                let flag_name = if flag == "node-id" {
                    "--node-id"
                } else {
                    "--raft-node-id"
                };
                let v = next_val(&mut parser)?;
                let id = v
                    .parse::<NodeId>()
                    .map_err(|_| format!("invalid {flag_name} `{v}`"))?;
                if id == 0 {
                    return Err(format!("{flag_name} must be >= 1"));
                }
                node_id = Some(id);
            }
            Long("raft-listen") => raft_listen = Some(next_val(&mut parser)?),
            Long("raft-addr-file") => raft_addr_file = Some(PathBuf::from(next_val(&mut parser)?)),
            Long("raft-peer") => raft_peers.push(parse_raft_peer(&next_val(&mut parser)?)?),
            Long("raft-lease-reads") => raft_lease_reads = Some(true),
            Long("no-raft-lease-reads") => raft_lease_reads = Some(false),
            Long("raft-lease-margin-ms") => {
                let v = next_val(&mut parser)?;
                let ms = v
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --raft-lease-margin-ms `{v}`"))?;
                raft_lease_margin_ms = Some(ms);
            }
            Long("raft-compact-bytes") => {
                let v = next_val(&mut parser)?;
                raft_compact_bytes = v
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --raft-compact-bytes `{v}`"))?;
            }
            Long("raft-max-snapshot-bytes") => {
                let v = next_val(&mut parser)?;
                raft_max_snapshot_bytes = v
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --raft-max-snapshot-bytes `{v}`"))?;
                if raft_max_snapshot_bytes == 0 {
                    return Err("--raft-max-snapshot-bytes must be >= 1".into());
                }
            }
            Long("remote-region") => {
                let spec = next_val(&mut parser)?;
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
            Long("blob-spill-threshold") => {
                let v = next_val(&mut parser)?;
                blob_spill_threshold = v
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --blob-spill-threshold `{v}`"))?;
            }
            Long("max-connections") => {
                let v = next_val(&mut parser)?;
                max_connections = v
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --max-connections `{v}`"))?;
                if max_connections == 0 {
                    return Err("--max-connections must be >= 1".into());
                }
            }
            Long("shutdown-timeout-ms") => {
                let v = next_val(&mut parser)?;
                shutdown_timeout = v
                    .parse::<u64>()
                    .map(Duration::from_millis)
                    .map_err(|_| format!("invalid --shutdown-timeout-ms `{v}`"))?;
            }
            Long("tls-cert") => tls_cert = Some(PathBuf::from(next_val(&mut parser)?)),
            Long("tls-key") => tls_key = Some(PathBuf::from(next_val(&mut parser)?)),
            Long("tls-trust-bundle") => {
                tls_trust_bundle = Some(PathBuf::from(next_val(&mut parser)?));
            }
            Long("tls-trust-domain") => tls_trust_domain = Some(next_val(&mut parser)?),
            Long("tls-region") => tls_region = Some(next_val(&mut parser)?),
            Long("tls-shard") => tls_shard = Some(next_val(&mut parser)?),
            Long("tls-server-name") => tls_server_name = Some(next_val(&mut parser)?),
            Long("tls-client-roles") => tls_client_roles = Some(next_val(&mut parser)?),
            Long("data-grant-keys") => grant_keys = Some(PathBuf::from(next_val(&mut parser)?)),
            Long("encryption-key-file") => {
                let path = PathBuf::from(next_val(&mut parser)?);
                if path.as_os_str().is_empty() {
                    return Err("--encryption-key-file must not be empty".into());
                }
                encryption_key_file = Some(path);
            }
            Long("tls-reload-interval-ms") => {
                let v = next_val(&mut parser)?;
                let ms = v
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --tls-reload-interval-ms `{v}`"))?;
                tls_reload_interval_ms = Some(ms);
            }
            arg => {
                return Err(format!("{}\n\n{}", arg.unexpected(), usage().trim_end()));
            }
        }
    }

    let resolved_durability = match durability {
        Some(d) => d,
        None => {
            if state_dir.is_some() {
                DurabilityMode::WalFdatasyncGroupCommit
            } else if node_id.is_some() {
                return Err(
                    "Raft mode (--raft-node-id / --node-id) requires --state-dir <DIR> or explicit --durability memory"
                        .into(),
                );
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
                    "--raft-listen, --raft-addr-file, --raft-peer, --raft-lease-reads, --no-raft-lease-reads and --raft-lease-margin-ms require --raft-node-id / --node-id"
                        .into(),
                );
            }
            None
        }
    };

    let any_tls = tls_cert.is_some()
        || tls_key.is_some()
        || tls_trust_bundle.is_some()
        || tls_trust_domain.is_some()
        || tls_region.is_some()
        || tls_shard.is_some()
        || tls_server_name.is_some()
        || tls_client_roles.is_some()
        || tls_reload_interval_ms.is_some();

    let tls = if any_tls {
        let cert_path = tls_cert.ok_or_else(|| {
            "--tls-cert, --tls-key, --tls-trust-bundle, and --tls-trust-domain must all be specified when TLS is enabled"
                .to_owned()
        })?;
        let key_path = tls_key.ok_or_else(|| {
            "--tls-cert, --tls-key, --tls-trust-bundle, and --tls-trust-domain must all be specified when TLS is enabled"
                .to_owned()
        })?;
        let trust_bundle_path = tls_trust_bundle.ok_or_else(|| {
            "--tls-cert, --tls-key, --tls-trust-bundle, and --tls-trust-domain must all be specified when TLS is enabled"
                .to_owned()
        })?;
        let trust_domain = tls_trust_domain.ok_or_else(|| {
            "--tls-cert, --tls-key, --tls-trust-bundle, and --tls-trust-domain must all be specified when TLS is enabled"
                .to_owned()
        })?;

        if cert_path.as_os_str().is_empty() {
            return Err("--tls-cert must not be empty".into());
        }
        if key_path.as_os_str().is_empty() {
            return Err("--tls-key must not be empty".into());
        }
        if trust_bundle_path.as_os_str().is_empty() {
            return Err("--tls-trust-bundle must not be empty".into());
        }
        if trust_domain.trim().is_empty() {
            return Err("--tls-trust-domain must not be empty".into());
        }
        let resolved_tls_region = tls_region.unwrap_or_else(|| region.clone());
        if resolved_tls_region.trim().is_empty() {
            return Err("--tls-region must not be empty".into());
        }
        let resolved_tls_shard = tls_shard.unwrap_or_else(|| DEFAULT_DATA_SVID_SHARD.to_owned());
        if resolved_tls_shard.trim().is_empty() {
            return Err("--tls-shard must not be empty".into());
        }
        let resolved_tls_server_name =
            tls_server_name.unwrap_or_else(|| DEFAULT_TLS_SERVER_NAME.to_owned());
        let _ = parse_tls_server_name(&resolved_tls_server_name).map_err(|e| e.to_string())?;
        let resolved_tls_client_roles = match tls_client_roles {
            Some(spec) => parse_svid_role_list(&spec).map_err(|e| e.to_string())?,
            None => DEFAULT_DATA_CLIENT_ROLES.to_vec(),
        };

        if is_unix_endpoint(&listen) {
            return Err(format!(
                "--tls-* cannot be used with a Unix domain socket --listen endpoint `{listen}`"
            ));
        }
        for (rname, raddr) in &remote_regions {
            if is_unix_endpoint(raddr) {
                return Err(format!(
                    "--tls-* cannot be used with a Unix domain socket --remote-region `{rname}={raddr}`"
                ));
            }
        }

        Some(TlsArgs {
            cert_path,
            key_path,
            trust_bundle_path,
            trust_domain,
            region: resolved_tls_region,
            shard: resolved_tls_shard,
            server_name: resolved_tls_server_name,
            client_roles: resolved_tls_client_roles,
            reload_interval_ms: tls_reload_interval_ms.unwrap_or(DEFAULT_SVID_RELOAD_INTERVAL_MS),
        })
    } else {
        None
    };

    if grant_keys.is_some() && tls.is_none() {
        return Err(
            "--data-grant-keys requires --tls-*: a grant is presented by a worker's SVID".into(),
        );
    }

    Ok(CliParseOutcome::Run(Box::new(CliArgs {
        listen,
        state_dir,
        blob_dir,
        addr_file,
        region,
        region_id,
        durability: resolved_durability,
        raft,
        tls,
        grant_keys,
        encryption_key_file,
        remote_regions,
        blob_spill_threshold,
        max_connections,
        shutdown_timeout,
        raft_compact_bytes,
        raft_max_snapshot_bytes,
    })))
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
    mtls: Option<&DataNodeMtlsConfig>,
) -> Result<Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>, String> {
    let raft_mtls = match mtls {
        Some(m) => Some(
            m.build_raft_peer_mtls()
                .map_err(|e| format!("failed to build Raft peer mTLS config: {e}"))?,
        ),
        None => None,
    };

    let listen_addr = to_socket_addr(&raft.listen)?;
    let bound = match &raft_mtls {
        Some(m) => BoundRaftNode::<DataRaftStateMachine>::bind_with_mtls(listen_addr, m.clone())
            .map_err(|e| format!("failed to bind mTLS --raft-listen {}: {e}", raft.listen))?,
        None => BoundRaftNode::<DataRaftStateMachine>::bind(listen_addr)
            .map_err(|e| format!("failed to bind --raft-listen {}: {e}", raft.listen))?,
    };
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
    if let Some(m) = raft_mtls {
        cfg = cfg.with_peer_mtls(m);
    }
    let proposal_timeout = cfg.default_timeout;
    let node = RaftNode::spawn(
        cfg,
        DataRaftStateMachine::new(cli.region.clone(), cli.region_id),
        Some(bound),
    )
    .map_err(|e| format!("failed to start Raft node {}: {e}", raft.node_id))?;
    Ok(Arc::new(
        RaftDataLog::from_node(Arc::new(node)).with_proposal_timeout(proposal_timeout),
    ))
}

#[cfg_attr(not(unix), allow(dead_code))]
fn reload_interval(reload_interval_ms: u64) -> Option<Duration> {
    (reload_interval_ms > 0).then(|| Duration::from_millis(reload_interval_ms))
}

#[cfg(unix)]
fn spawn_tls_reloader(
    reloader: PemSvidReloader,
    reload_interval_ms: u64,
) -> Result<PemSvidReloadHandle, String> {
    let interval = reload_interval(reload_interval_ms);
    let mut last_periodic_err: Option<String> = None;
    spawn_pem_reloader(reloader, interval, move |trigger, res| match res {
        Ok(PemReloadOutcome::Swapped(svid_id)) => {
            last_periodic_err = None;
            let suffix = match trigger {
                PemReloadTrigger::Sighup => " on SIGHUP",
                PemReloadTrigger::Interval => "",
            };
            eprintln!(
                "rvisor-infra-data: reloaded TLS SVID and trust bundle{suffix} (identity={})",
                svid_id.to_spiffe_uri()
            );
        }
        Ok(PemReloadOutcome::Unchanged) => {
            last_periodic_err = None;
        }
        Err(err) if trigger == PemReloadTrigger::Sighup => {
            eprintln!(
                "rvisor-infra-data: SIGHUP TLS reload failed (retaining active identity): {err}"
            );
        }
        Err(err) => {
            let msg = err.to_string();
            if last_periodic_err.as_deref() != Some(msg.as_str()) {
                eprintln!(
                    "rvisor-infra-data: periodic TLS reload failed (retaining active identity): {msg}"
                );
                last_periodic_err = Some(msg);
            }
        }
    })
    .map_err(|e| format!("failed to start TLS SVID reloader: {e}"))
}

#[cfg(unix)]
struct EncryptionKeyReloadGuard {
    sig_id: signal_hook::SigId,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl Drop for EncryptionKeyReloadGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        signal_hook::low_level::unregister(self.sig_id);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(unix)]
fn spawn_encryption_key_reloader(
    ring: Arc<RwLock<KeyRing>>,
    path: PathBuf,
) -> Result<EncryptionKeyReloadGuard, String> {
    let pending = Arc::new(AtomicBool::new(false));
    let sig_id = signal_hook::flag::register(signal_hook::consts::SIGHUP, Arc::clone(&pending))
        .map_err(|e| format!("failed to install SIGHUP handler for encryption key reload: {e}"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let join = thread::Builder::new()
        .name("rvisor-data-key-reload".into())
        .spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                if pending.swap(false, Ordering::AcqRel) {
                    match KeyRing::reload_into(&ring, &path) {
                        Ok(primary) => {
                            eprintln!(
                                "rvisor-infra-data: reloaded encryption key ring on SIGHUP (primary_key_id={primary})"
                            );
                        }
                        Err(err) => {
                            eprintln!(
                                "rvisor-infra-data: SIGHUP encryption key reload failed (retaining active ring): {err}"
                            );
                        }
                    }
                }
                thread::sleep(Duration::from_millis(25));
            }
        })
        .map_err(|e| format!("failed to spawn encryption key reloader thread: {e}"))?;
    Ok(EncryptionKeyReloadGuard {
        sig_id,
        stop,
        join: Some(join),
    })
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
    let cli = match parse_args(&raw_args)? {
        CliParseOutcome::Help => {
            print!("{}", usage());
            return Ok(());
        }
        CliParseOutcome::Version => {
            println!(
                "{}",
                format_version("rvisor-infra-data", BINARY_VERSION_TAG)
            );
            return Ok(());
        }
        CliParseOutcome::Run(cli) => *cli,
    };
    let mtls = match cli.tls {
        Some(ref tls) => Some(
            DataNodeMtlsConfig::from_pem_files(
                &tls.cert_path,
                &tls.key_path,
                &tls.trust_bundle_path,
                &tls.trust_domain,
                &tls.region,
                &tls.shard,
                cli.raft.is_some(),
            )
            .map_err(|e| format!("failed to load TLS SVID configuration: {e}"))?
            .with_server_name(&tls.server_name)
            .with_client_roles(tls.client_roles.clone()),
        ),
        None => None,
    };

    let encryption_key_ring = match cli.encryption_key_file {
        Some(ref path) => {
            let ring = KeyRing::load_from_file(path).map_err(|e| {
                format!(
                    "failed to load --encryption-key-file {}: {e}",
                    path.display()
                )
            })?;
            Some(Arc::new(RwLock::new(ring)))
        }
        None => None,
    };

    // Before anything is published: whoever learns the address may signal at once.
    let stop = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    stop_on_signals(&stop, cli.shutdown_timeout + SHUTDOWN_HARD_SLACK)?;
    #[cfg(unix)]
    let pem_reload_guard = match (&mtls, &cli.tls) {
        (Some(mtls), Some(tls)) => Some(spawn_tls_reloader(
            mtls.reloader().clone(),
            tls.reload_interval_ms,
        )?),
        _ => None,
    };
    #[cfg(unix)]
    let key_reload_guard = match (&encryption_key_ring, &cli.encryption_key_file) {
        (Some(ring), Some(path)) => Some(spawn_encryption_key_reloader(
            Arc::clone(ring),
            path.clone(),
        )?),
        _ => None,
    };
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
        Some(ref raft) => Some(start_raft(&cli, raft, mtls.as_ref())?),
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

    let peer_tls_config = match &mtls {
        Some(m) => Some(
            m.build_remote_region_client_tls()
                .map_err(|e| format!("failed to build remote-region mTLS client config: {e}"))?,
        ),
        None => None,
    };
    let peer_tls_server_name = match &cli.tls {
        Some(t) => Some(parse_tls_server_name(&t.server_name).map_err(|e| e.to_string())?),
        None => None,
    };

    let cfg = DataServiceConfig {
        region_name: cli.region.clone(),
        region_id: cli.region_id,
        blob_spill_threshold: cli.blob_spill_threshold,
        remote_regions: cli.remote_regions.clone(),
        peer_tls_config,
        peer_tls_server_name,
        raft_compact_bytes: cli.raft_compact_bytes,
        raft_max_snapshot_bytes: cli.raft_max_snapshot_bytes,
        encryption_key_ring,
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

    if let (Some(path), Some(tls)) = (&cli.grant_keys, &cli.tls) {
        let keys = std::fs::read_to_string(path)
            .map_err(|e| e.to_string())
            .and_then(|text| parse_data_grant_key_file(&text).map_err(|e| e.to_string()))
            .map_err(|e| format!("failed to load --data-grant-keys {}: {e}", path.display()))?;
        service.require_grants(
            DataGrantVerifier::new(keys),
            format!("{}/{}", tls.trust_domain, tls.shard),
        );
    }

    let endpoint = ListenEndpoint::parse(&cli.listen)
        .map_err(|e| format!("invalid --listen endpoint: {e}"))?;
    let mut server = DataServer::bind(endpoint, service)
        .map_err(|e| format!("failed to bind listener: {e}"))?
        .with_max_connections(cli.max_connections)
        .with_shutdown_timeout(cli.shutdown_timeout);
    if let Some(ref mtls) = mtls {
        let server_tls = mtls
            .build_rvdt_server_tls()
            .map_err(|e| format!("failed to build RVDT mTLS server config: {e}"))?;
        server = server
            .with_tls_config(server_tls)
            .map_err(|e| format!("failed to enable TLS on listener: {e}"))?
            .with_tls_peer_identity(mtls.trust_domain(), mtls.expected_shard());
    }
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

    let served = server.serve_until(Arc::clone(&stop));
    #[cfg(unix)]
    drop(key_reload_guard);
    #[cfg(unix)]
    drop(pem_reload_guard);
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
#[path = "main_test.rs"]
mod tests;
