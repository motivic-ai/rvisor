#![forbid(unsafe_code)]

//! Runnable shared volume metadata service binary (`rvisor-infra-volume`).
//!
//! Supports standalone durable local WAL (`LocalWalVolumeLog`) as well as multi-node replicated
//! Raft clusters (`RaftNode<VolumeRaftStateMachine>` + `RaftVolumeLog::from_node`) with automatic
//! CRC32C `RVVR` snapshot compaction and optional `rvisor-infra-svid` mTLS 1.3 transport on both
//! client-facing `RVVM` and inter-node Raft peer links.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::LocalDirStore;
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, DEFAULT_ELECTION_TIMEOUT_MIN_MS, DEFAULT_LEASE_MARGIN_MS,
    DEFAULT_RAFT_TLS_SERVER_NAME, MIN_LEASE_MARGIN_MS, NodeId, RaftConfig, RaftNode,
    RaftPeerMtlsConfig, WalDurability,
};
use rvisor_infra_svid::SvidRoleKind;
use rvisor_infra_volume::{
    DEFAULT_SVID_RELOAD_INTERVAL_MS, ListenEndpoint, LocalWalVolumeLog, RaftVolumeLog, SystemClock,
    VolumeLog, VolumeRaftMtlsConfig, VolumeRaftStateMachine, VolumeServer, VolumeService,
    VolumeServiceConfig, load_svid_from_pem_files, validate_raft_state_dir,
};
use rvisor_protocol::BINARY_VERSION_TAG;

const DEFAULT_RAFT_COMPACT_EVERY: u64 = 1_024;
const DEFAULT_SHUTDOWN_TRANSFER_MS: u64 = 2_000;
const PEER_ADDR_FILE_WAIT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Eq, PartialEq)]
struct RaftPeerArg {
    id: NodeId,
    raft_addr: String,
    client_addr: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DurabilityArg {
    Memory,
    Buffered,
    Fdatasync,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RaftCliArgs {
    node_id: NodeId,
    listen: String,
    addr_file: Option<PathBuf>,
    peers: Vec<RaftPeerArg>,
    lease_reads: bool,
    lease_margin_ms: u64,
    compact_every: u64,
    shutdown_transfer_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct TlsCliArgs {
    cert_path: PathBuf,
    key_path: PathBuf,
    trust_bundle_path: PathBuf,
    trust_domain: String,
    region: String,
    cluster: Option<String>,
    server_name: String,
    client_roles: Vec<SvidRoleKind>,
    reload_interval_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CliArgs {
    listen: String,
    blob_dir: PathBuf,
    state_dir: Option<PathBuf>,
    addr_file: Option<PathBuf>,
    recall_silence_ms: u64,
    leader_grace_ms: u64,
    durability: DurabilityArg,
    raft: Option<RaftCliArgs>,
    tls: Option<TlsCliArgs>,
}

type StatefulRaftLog = Arc<RaftVolumeLog<RaftNode<VolumeRaftStateMachine>>>;

#[derive(Debug, Eq, PartialEq)]
enum ParseAction {
    Run(Box<CliArgs>),
    PrintHelp,
    PrintVersion,
}

fn usage() -> &'static str {
    "Usage: rvisor-infra-volume --blob-dir <dir> [--state-dir <dir>] [--listen <host:port|unix:///path>] \
[--addr-file <path>] [--recall-silence-ms <ms>] [--leader-grace-ms <ms>] \
[--durability <memory|buffered|fdatasync>] \
[--node-id <u64> [--raft-listen <host:port>] [--raft-addr-file <path>] \
[--raft-peer <id>=<raft_addr>[=<client_addr>]]... \
[--raft-lease-reads|--no-raft-lease-reads] [--raft-lease-margin-ms <ms>] \
[--raft-compact-every <entries>] [--shutdown-transfer-ms <ms>]] \
[--tls-cert <pem> --tls-key <pem> --tls-trust-bundle <pem> --tls-trust-domain <domain> --tls-region <region> \
[--tls-cluster <name>] [--tls-server-name <sni>] [--tls-client-roles <csv>] [--tls-reload-interval-ms <ms>]] \
[-V|--version] [-h|--help]\n\
Note: When --tls-* is configured on Unix, sending SIGHUP triggers an immediate SVID PEM hot-reload."
}

fn print_usage() {
    eprintln!("{}", usage());
}

fn parse_raft_peer(spec: &str) -> Result<RaftPeerArg, String> {
    let mut parts = spec.splitn(3, '=');
    let id_str = parts.next().unwrap_or("");
    let raft_addr = parts.next().ok_or_else(|| {
        format!("invalid --raft-peer `{spec}` (expected <id>=<raft_addr>[=<client_addr>])")
    })?;
    let client_addr = parts.next().map(str::to_owned);
    let id = id_str
        .parse::<NodeId>()
        .map_err(|_| format!("invalid node id `{id_str}` in --raft-peer `{spec}`"))?;
    if id == 0 {
        return Err(format!(
            "invalid node id 0 in --raft-peer `{spec}` (must be >= 1)"
        ));
    }
    if raft_addr.is_empty() {
        return Err(format!("empty raft address in --raft-peer `{spec}`"));
    }
    if let Some(ref c) = client_addr
        && c.is_empty()
    {
        return Err(format!("empty client address in --raft-peer `{spec}`"));
    }
    Ok(RaftPeerArg {
        id,
        raft_addr: raft_addr.to_owned(),
        client_addr,
    })
}

fn parse_role_kind(name: &str) -> Result<SvidRoleKind, String> {
    match name.trim().to_ascii_lowercase().as_str() {
        "worker" => Ok(SvidRoleKind::Worker),
        "switch" => Ok(SvidRoleKind::Switch),
        "edge" => Ok(SvidRoleKind::Edge),
        "api" => Ok(SvidRoleKind::Api),
        "scheduler" => Ok(SvidRoleKind::Scheduler),
        "log" => Ok(SvidRoleKind::Log),
        "membership" => Ok(SvidRoleKind::Membership),
        "autoscaler" => Ok(SvidRoleKind::Autoscaler),
        other => Err(format!(
            "unknown --tls-client-roles entry `{other}` (expected worker|switch|edge|api|scheduler|log|membership|autoscaler)"
        )),
    }
}

fn parse_role_list(spec: &str) -> Result<Vec<SvidRoleKind>, String> {
    let mut roles = Vec::new();
    for part in spec.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            return Err(format!("empty role entry in --tls-client-roles `{spec}`"));
        }
        let kind = parse_role_kind(trimmed)?;
        if !roles.contains(&kind) {
            roles.push(kind);
        }
    }
    if roles.is_empty() {
        return Err("--tls-client-roles must list at least one role".into());
    }
    Ok(roles)
}

fn parse_args(args: &[String]) -> Result<ParseAction, String> {
    let mut listen: Option<String> = None;
    let mut blob_dir: Option<PathBuf> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut addr_file: Option<PathBuf> = None;
    let defaults = VolumeServiceConfig::default();
    let mut recall_silence_ms = defaults.recall_silence_ms;
    let mut leader_grace_ms = defaults.leader_grace_ms;
    let mut durability: Option<DurabilityArg> = None;

    let mut node_id: Option<NodeId> = None;
    let mut raft_listen: Option<String> = None;
    let mut raft_addr_file: Option<PathBuf> = None;
    let mut raft_peers: Vec<RaftPeerArg> = Vec::new();
    let mut raft_lease_reads: Option<bool> = None;
    let mut raft_lease_margin_ms: Option<u64> = None;
    let mut raft_compact_every: Option<u64> = None;
    let mut shutdown_transfer_ms: Option<u64> = None;

    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut tls_trust_bundle: Option<PathBuf> = None;
    let mut tls_trust_domain: Option<String> = None;
    let mut tls_region: Option<String> = None;
    let mut tls_cluster: Option<String> = None;
    let mut tls_server_name: Option<String> = None;
    let mut tls_client_roles: Option<Vec<SvidRoleKind>> = None;
    let mut tls_reload_interval_ms: Option<u64> = None;

    let mut i = 0usize;
    while i < args.len() {
        let raw = &args[i];
        if raw == "-V" || raw == "--version" {
            return Ok(ParseAction::PrintVersion);
        }
        if raw == "-h" || raw == "--help" {
            return Ok(ParseAction::PrintHelp);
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
                .ok_or_else(|| format!("{flag} requires a value"))
        };

        match flag {
            "--listen" => listen = Some(next_val()?),
            "--blob-dir" => blob_dir = Some(PathBuf::from(next_val()?)),
            "--state-dir" => state_dir = Some(PathBuf::from(next_val()?)),
            "--addr-file" => addr_file = Some(PathBuf::from(next_val()?)),
            "--recall-silence-ms" => {
                let val = next_val()?;
                recall_silence_ms = val
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --recall-silence-ms value: {val}"))?;
            }
            "--leader-grace-ms" => {
                let val = next_val()?;
                leader_grace_ms = val
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --leader-grace-ms value: {val}"))?;
            }
            "--durability" => {
                let val = next_val()?;
                durability = Some(match val.as_str() {
                    "memory" => DurabilityArg::Memory,
                    "buffered" => DurabilityArg::Buffered,
                    "fdatasync" => DurabilityArg::Fdatasync,
                    other => {
                        return Err(format!(
                            "invalid --durability `{other}` (expected memory|buffered|fdatasync)"
                        ));
                    }
                });
            }
            "--node-id" => {
                let val = next_val()?;
                let id = val
                    .parse::<NodeId>()
                    .map_err(|_| format!("invalid --node-id value: {val}"))?;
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
                let val = next_val()?;
                raft_lease_margin_ms = Some(
                    val.parse::<u64>()
                        .map_err(|_| format!("invalid --raft-lease-margin-ms value: {val}"))?,
                );
            }
            "--raft-compact-every" => {
                let val = next_val()?;
                raft_compact_every = Some(
                    val.parse::<u64>()
                        .map_err(|_| format!("invalid --raft-compact-every value: {val}"))?,
                );
            }
            "--shutdown-transfer-ms" => {
                let val = next_val()?;
                shutdown_transfer_ms = Some(
                    val.parse::<u64>()
                        .map_err(|_| format!("invalid --shutdown-transfer-ms value: {val}"))?,
                );
            }
            "--tls-cert" => tls_cert = Some(PathBuf::from(next_val()?)),
            "--tls-key" => tls_key = Some(PathBuf::from(next_val()?)),
            "--tls-trust-bundle" => tls_trust_bundle = Some(PathBuf::from(next_val()?)),
            "--tls-trust-domain" => tls_trust_domain = Some(next_val()?),
            "--tls-region" => tls_region = Some(next_val()?),
            "--tls-cluster" => tls_cluster = Some(next_val()?),
            "--tls-server-name" => tls_server_name = Some(next_val()?),
            "--tls-client-roles" => tls_client_roles = Some(parse_role_list(&next_val()?)?),
            "--tls-reload-interval-ms" => {
                let val = next_val()?;
                tls_reload_interval_ms = Some(
                    val.parse::<u64>()
                        .map_err(|_| format!("invalid --tls-reload-interval-ms value: {val}"))?,
                );
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
        i += 1;
    }

    let blob_dir = blob_dir.ok_or("missing required --blob-dir <dir>")?;
    let resolved_durability = match durability {
        Some(d) => d,
        None => {
            if state_dir.is_some() || node_id.is_none() {
                DurabilityArg::Fdatasync
            } else {
                DurabilityArg::Memory
            }
        }
    };

    if node_id.is_none() {
        if state_dir.is_none() {
            return Err("missing required --state-dir <dir>".into());
        }
        if resolved_durability != DurabilityArg::Fdatasync {
            return Err(
                "--durability memory|buffered is only supported in Raft mode (pass --node-id <u64>)"
                    .into(),
            );
        }
        if raft_listen.is_some()
            || raft_addr_file.is_some()
            || !raft_peers.is_empty()
            || raft_lease_reads.is_some()
            || raft_lease_margin_ms.is_some()
            || raft_compact_every.is_some()
            || shutdown_transfer_ms.is_some()
        {
            return Err(
                "--raft-listen, --raft-addr-file, --raft-peer, --raft-lease-reads, --no-raft-lease-reads, --raft-lease-margin-ms, --raft-compact-every, and --shutdown-transfer-ms require --node-id"
                    .into(),
            );
        }
    } else if resolved_durability != DurabilityArg::Memory && state_dir.is_none() {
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
            Some(RaftCliArgs {
                node_id,
                listen: raft_listen.unwrap_or_else(|| "127.0.0.1:0".into()),
                addr_file: raft_addr_file,
                peers: raft_peers,
                lease_reads,
                lease_margin_ms,
                compact_every: raft_compact_every.unwrap_or(DEFAULT_RAFT_COMPACT_EVERY),
                shutdown_transfer_ms: shutdown_transfer_ms.unwrap_or(DEFAULT_SHUTDOWN_TRANSFER_MS),
            })
        }
        None => None,
    };

    let any_tls = tls_cert.is_some()
        || tls_key.is_some()
        || tls_trust_bundle.is_some()
        || tls_trust_domain.is_some()
        || tls_region.is_some()
        || tls_cluster.is_some()
        || tls_server_name.is_some()
        || tls_client_roles.is_some()
        || tls_reload_interval_ms.is_some();
    let tls = if any_tls {
        let cert_path = tls_cert.ok_or("mTLS requires --tls-cert <pem>")?;
        let key_path = tls_key.ok_or("mTLS requires --tls-key <pem>")?;
        let trust_bundle_path = tls_trust_bundle.ok_or("mTLS requires --tls-trust-bundle <pem>")?;
        let trust_domain = tls_trust_domain.ok_or("mTLS requires --tls-trust-domain <domain>")?;
        let region = tls_region.ok_or("mTLS requires --tls-region <region>")?;
        if trust_domain.is_empty() {
            return Err("--tls-trust-domain must be non-empty".into());
        }
        if region.is_empty() {
            return Err("--tls-region must be non-empty".into());
        }
        if let Some(ref c) = tls_cluster
            && c.is_empty()
        {
            return Err("--tls-cluster must be non-empty".into());
        }
        let server_name =
            tls_server_name.unwrap_or_else(|| DEFAULT_RAFT_TLS_SERVER_NAME.to_owned());
        if server_name.is_empty() {
            return Err("--tls-server-name must be non-empty".into());
        }
        let client_roles = tls_client_roles.unwrap_or_else(|| {
            vec![
                SvidRoleKind::Worker,
                SvidRoleKind::Api,
                SvidRoleKind::Scheduler,
                SvidRoleKind::Log,
            ]
        });
        Some(TlsCliArgs {
            cert_path,
            key_path,
            trust_bundle_path,
            trust_domain,
            region,
            cluster: tls_cluster,
            server_name,
            client_roles,
            reload_interval_ms: tls_reload_interval_ms.unwrap_or(DEFAULT_SVID_RELOAD_INTERVAL_MS),
        })
    } else {
        None
    };

    Ok(ParseAction::Run(Box::new(CliArgs {
        listen: listen.unwrap_or_else(|| "127.0.0.1:0".into()),
        blob_dir,
        state_dir,
        addr_file,
        recall_silence_ms,
        leader_grace_ms,
        durability: resolved_durability,
        raft,
        tls,
    })))
}

fn write_socket_addr_file(path: &Path, addr: SocketAddr) -> Result<(), String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create dir for {}: {e}", path.display()))?;
    }
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();
    let tmp = loop {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".raft-addr.tmp-{pid}-{n}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut f) => {
                writeln!(f, "{addr}")
                    .and_then(|()| f.sync_all())
                    .map_err(|e| format!("failed writing {}: {e}", candidate.display()))?;
                break candidate;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "failed to create temp addr file {}: {e}",
                    candidate.display()
                ));
            }
        }
    };
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("failed to publish addr file {}: {e}", path.display())
    })
}

fn resolve_addr_spec(spec: &str, stop: &AtomicBool) -> Result<String, String> {
    let Some(path) = spec.strip_prefix('@') else {
        return Ok(spec.to_owned());
    };
    let deadline = Instant::now() + PEER_ADDR_FILE_WAIT;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(format!("interrupted while waiting for addr file {path}"));
        }
        if let Ok(s) = fs::read_to_string(Path::new(path)) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_owned());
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

#[cfg(unix)]
fn install_signal_handlers(stop: &Arc<AtomicBool>) -> Result<(), String> {
    use signal_hook::consts::{SIGINT, SIGTERM};
    for sig in [SIGTERM, SIGINT] {
        signal_hook::flag::register_conditional_shutdown(sig, 1, Arc::clone(stop))
            .and_then(|_| signal_hook::flag::register(sig, Arc::clone(stop)))
            .map_err(|e| format!("failed to install signal handler for signal {sig}: {e}"))?;
    }
    Ok(())
}

fn start_raft(
    cli: &CliArgs,
    raft: &RaftCliArgs,
    service_cfg: &VolumeServiceConfig,
    peer_mtls: Option<RaftPeerMtlsConfig>,
    stop: &Arc<AtomicBool>,
) -> Result<(StatefulRaftLog, SocketAddr), String> {
    let wal_durability = match cli.durability {
        DurabilityArg::Memory => WalDurability::InMemory,
        DurabilityArg::Buffered => WalDurability::WriteOnly,
        DurabilityArg::Fdatasync => WalDurability::Fdatasync,
    };
    let raft_dir = match wal_durability {
        WalDurability::InMemory => None,
        _ => cli.state_dir.as_ref().map(|d| d.join("raft")),
    };
    if let Some(ref dir) = raft_dir {
        validate_raft_state_dir(dir, wal_durability)
            .map_err(|e| format!("failed to validate Raft state dir {}: {e}", dir.display()))?;
    }

    let bind_addr = to_socket_addr(&raft.listen)?;
    let bound = match peer_mtls.clone() {
        Some(mtls) => BoundRaftNode::<VolumeRaftStateMachine>::bind_with_mtls(bind_addr, mtls)
            .map_err(|e| format!("failed to bind mTLS --raft-listen {}: {e}", raft.listen))?,
        None => BoundRaftNode::<VolumeRaftStateMachine>::bind(bind_addr)
            .map_err(|e| format!("failed to bind --raft-listen {}: {e}", raft.listen))?,
    };
    let bound_raft_addr = bound.addr;
    if let Some(ref path) = raft.addr_file {
        write_socket_addr_file(path, bound_raft_addr)?;
    }

    let mut members = vec![(raft.node_id, bound_raft_addr)];
    for p in &raft.peers {
        let resolved = resolve_addr_spec(&p.raft_addr, stop)?;
        members.push((p.id, to_socket_addr(&resolved)?));
    }
    members.sort_unstable_by_key(|&(id, _)| id);
    let cluster = ClusterConfig::try_voters_only(members)
        .map_err(|e| format!("invalid Raft membership: {e}"))?;

    let mut cfg = RaftConfig::new(raft.node_id, cluster, wal_durability, raft_dir);
    cfg.lease_reads = raft.lease_reads;
    cfg.lease_margin_ms = raft.lease_margin_ms;
    if let Some(mtls) = peer_mtls {
        cfg = cfg.with_peer_mtls(mtls);
    }

    let sm =
        VolumeRaftStateMachine::with_config(service_cfg.clone()).with_stop_signal(Arc::clone(stop));
    let fatal_handle = sm.fatal_handle();
    let node = RaftNode::spawn(cfg, sm, Some(bound))
        .map_err(|e| format!("failed to start Raft node {}: {e}", raft.node_id))?;

    Ok((
        Arc::new(RaftVolumeLog::from_node_with_handle(
            Arc::new(node),
            fatal_handle,
        )),
        bound_raft_addr,
    ))
}

struct RaftShutdownGuard {
    raft_log: Option<StatefulRaftLog>,
    shutdown_transfer_ms: u64,
}

impl RaftShutdownGuard {
    fn new(raft_log: Option<StatefulRaftLog>, shutdown_transfer_ms: u64) -> Self {
        Self {
            raft_log,
            shutdown_transfer_ms,
        }
    }

    fn shutdown_now(&mut self) {
        if let Some(rl) = self.raft_log.take() {
            if rl.fatal_error().is_some() {
                rl.shutdown();
            } else {
                let _ = rl.graceful_shutdown(Duration::from_millis(self.shutdown_transfer_ms));
            }
        }
    }
}

impl Drop for RaftShutdownGuard {
    fn drop(&mut self) {
        self.shutdown_now();
    }
}

fn run() -> Result<(), String> {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    let cli = match parse_args(&raw_args)? {
        ParseAction::PrintVersion => {
            println!("rvisor-infra-volume {BINARY_VERSION_TAG}");
            return Ok(());
        }
        ParseAction::PrintHelp => {
            println!("{}", usage());
            return Ok(());
        }
        ParseAction::Run(cli) => cli,
    };

    let stop = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    install_signal_handlers(&stop)?;

    let raft_addr_file = cli.raft.as_ref().and_then(|r| r.addr_file.as_ref());
    for path in cli.addr_file.iter().chain(raft_addr_file) {
        match fs::remove_file(path) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                return Err(format!(
                    "failed to remove stale addr file {}: {e}",
                    path.display()
                ));
            }
            _ => {}
        }
    }

    let endpoint = ListenEndpoint::parse(&cli.listen)
        .map_err(|e| format!("invalid --listen endpoint: {e}"))?;
    #[cfg(unix)]
    if cli.tls.is_some() && matches!(endpoint, ListenEndpoint::Unix(_)) {
        return Err(
            "TLS configuration is only supported for TCP listeners, not Unix domain sockets".into(),
        );
    }

    #[cfg(unix)]
    let mut _svid_sighup_reloader = None;
    let (rvvm_tls_cfg, raft_peer_mtls, _svid_reloader) = match &cli.tls {
        Some(tls) => {
            let material = load_svid_from_pem_files(
                &tls.cert_path,
                &tls.key_path,
                &tls.trust_bundle_path,
                &tls.trust_domain,
            )
            .map_err(|e| format!("failed to load mTLS SVID material: {e}"))?;
            let reloader = if tls.reload_interval_ms > 0 {
                Some(
                    material
                        .spawn_pem_reloader(
                            tls.cert_path.clone(),
                            tls.key_path.clone(),
                            tls.trust_bundle_path.clone(),
                            Duration::from_millis(tls.reload_interval_ms),
                        )
                        .map_err(|e| format!("failed to start SVID PEM reloader: {e}"))?,
                )
            } else {
                None
            };
            #[cfg(unix)]
            {
                _svid_sighup_reloader = Some(
                    material
                        .spawn_sighup_reloader(
                            tls.cert_path.clone(),
                            tls.key_path.clone(),
                            tls.trust_bundle_path.clone(),
                        )
                        .map_err(|e| format!("failed to start SIGHUP SVID PEM reloader: {e}"))?,
                );
            }
            let mut mtls_cfg = VolumeRaftMtlsConfig::new(
                material.resolver,
                material.trust_bundle,
                tls.trust_domain.clone(),
                tls.region.clone(),
            )
            .with_server_name(tls.server_name.clone());
            if let Some(ref cluster) = tls.cluster {
                mtls_cfg = mtls_cfg.with_cluster(cluster.clone());
            }
            let server_tls = mtls_cfg
                .build_rvvm_server_tls(tls.client_roles.iter().copied())
                .map_err(|e| format!("failed to build RVVM mTLS config: {e}"))?;
            let peer_mtls = if cli.raft.is_some() {
                Some(
                    mtls_cfg
                        .build_raft_peer_mtls()
                        .map_err(|e| format!("failed to build Raft peer mTLS config: {e}"))?,
                )
            } else {
                None
            };
            (Some(server_tls), peer_mtls, reloader)
        }
        None => (None, None, None),
    };

    let store = Arc::new(
        LocalDirStore::open(&cli.blob_dir)
            .map_err(|e| format!("failed to open blob dir {}: {e}", cli.blob_dir.display()))?,
    );

    let cfg = VolumeServiceConfig {
        recall_silence_ms: cli.recall_silence_ms,
        leader_grace_ms: cli.leader_grace_ms,
        ..VolumeServiceConfig::default()
    };

    let (log, raft_log, bound_raft_addr): (
        Arc<dyn VolumeLog>,
        Option<StatefulRaftLog>,
        Option<SocketAddr>,
    ) = match &cli.raft {
        Some(raft) => {
            let (rl, raddr) = start_raft(&cli, raft, &cfg, raft_peer_mtls, &stop)?;
            (Arc::clone(&rl) as Arc<dyn VolumeLog>, Some(rl), Some(raddr))
        }
        None => {
            let state_dir = cli
                .state_dir
                .as_ref()
                .expect("validated: --state-dir required in LocalWal mode");
            let wal =
                Arc::new(LocalWalVolumeLog::open(state_dir).map_err(|e| {
                    format!("failed to open state dir {}: {e}", state_dir.display())
                })?);
            (wal, None, None)
        }
    };

    let mut raft_guard = RaftShutdownGuard::new(
        raft_log.clone(),
        cli.raft.as_ref().map_or(0, |r| r.shutdown_transfer_ms),
    );

    let service = Arc::new(
        VolumeService::open(store, log, Arc::new(SystemClock), None, cfg)
            .map_err(|e| format!("failed to initialize volume service: {e}"))?,
    );

    let mut server = VolumeServer::bind(endpoint, Arc::clone(&service))
        .map_err(|e| format!("failed to bind listener: {e}"))?;
    if let Some(tls_cfg) = rvvm_tls_cfg {
        server = server
            .with_tls_config(tls_cfg)
            .map_err(|e| format!("failed to enable RVVM mTLS: {e}"))?;
    }

    let bound_client_addr = server.bound_addr().to_string();

    let mut helper_threads: Vec<thread::JoinHandle<()>> = Vec::new();
    if let (Some(rl), Some(raft)) = (&raft_log, &cli.raft) {
        rl.set_peer_addr(raft.node_id, bound_client_addr.clone());
        for p in &raft.peers {
            let Some(spec) = p.client_addr.clone() else {
                continue;
            };
            let rl_bg = Arc::clone(rl);
            let stop_bg = Arc::clone(&stop);
            let peer_id = p.id;
            if let Ok(h) = thread::Builder::new()
                .name(format!("rvisor-vol-peer-addr-{peer_id}"))
                .spawn(move || match resolve_addr_spec(&spec, &stop_bg) {
                    Ok(addr) => rl_bg.set_peer_addr(peer_id, addr),
                    Err(e) => {
                        if !stop_bg.load(Ordering::Relaxed) {
                            eprintln!(
                                "rvisor-infra-volume: failed resolving client addr for peer {peer_id}: {e}"
                            );
                        }
                    }
                })
            {
                helper_threads.push(h);
            }
        }

        if raft.compact_every > 0 {
            let rl_bg = Arc::clone(rl);
            let stop_bg = Arc::clone(&stop);
            let compact_every = raft.compact_every;
            if let Ok(h) = thread::Builder::new()
                .name("rvisor-vol-raft-compact".into())
                .spawn(move || {
                    while !stop_bg.load(Ordering::Relaxed) {
                        if rl_bg.fatal_error().is_some() {
                            stop_bg.store(true, Ordering::SeqCst);
                            break;
                        }
                        let applied = rl_bg.applied_index();
                        let snap = rl_bg.snapshot_index();
                        if applied.saturating_sub(snap) >= compact_every {
                            let _ = rl_bg.compact_up_to(applied);
                            if rl_bg.fatal_error().is_some() {
                                stop_bg.store(true, Ordering::SeqCst);
                                break;
                            }
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                })
            {
                helper_threads.push(h);
            }
        }
    }

    if let Some(fatal) = service.fatal_error() {
        stop.store(true, Ordering::SeqCst);
        for h in helper_threads {
            let _ = h.join();
        }
        raft_guard.shutdown_now();
        return Err(format!("volume server halted before listening: {fatal}"));
    }

    if let Some(addr_file) = &cli.addr_file {
        server
            .write_addr_file(addr_file)
            .map_err(|e| format!("failed to write addr file {}: {e}", addr_file.display()))?;
    }

    if let Some(raddr) = bound_raft_addr {
        println!("raft_listening={raddr}");
    }
    println!("listening={bound_client_addr}");
    let _ = io::stdout().flush();

    let serve_res = server
        .serve_until(Arc::clone(&stop))
        .map_err(|e| format!("volume server exited with error: {e}"));

    stop.store(true, Ordering::SeqCst);
    for h in helper_threads {
        let _ = h.join();
    }
    raft_guard.shutdown_now();

    serve_res
}

fn main() {
    if let Err(err) = run() {
        eprintln!("rvisor-infra-volume: {err}");
        print_usage();
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<ParseAction, String> {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        parse_args(&owned)
    }

    #[test]
    fn parse_version_and_help() {
        assert_eq!(parse(&["-V"]).unwrap(), ParseAction::PrintVersion);
        assert_eq!(parse(&["--version"]).unwrap(), ParseAction::PrintVersion);
        assert_eq!(parse(&["-h"]).unwrap(), ParseAction::PrintHelp);
        assert_eq!(parse(&["--help"]).unwrap(), ParseAction::PrintHelp);
    }

    #[test]
    fn parse_local_wal_defaults_and_rejects_raft_flags_without_node_id() {
        let ParseAction::Run(cli) =
            parse(&["--blob-dir", "/tmp/b", "--state-dir", "/tmp/s"]).unwrap()
        else {
            panic!("expected Run");
        };
        assert_eq!(cli.listen, "127.0.0.1:0");
        assert_eq!(cli.durability, DurabilityArg::Fdatasync);
        assert!(cli.raft.is_none());
        assert!(cli.tls.is_none());

        assert!(parse(&["--blob-dir", "/tmp/b"]).is_err());
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--raft-listen",
                "127.0.0.1:0"
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--durability",
                "memory"
            ])
            .is_err()
        );
    }

    #[test]
    fn parse_raft_flags_peers_and_validations() {
        let ParseAction::Run(cli) = parse(&[
            "--blob-dir=/tmp/b",
            "--state-dir=/tmp/s",
            "--node-id",
            "1",
            "--raft-listen=127.0.0.1:0",
            "--raft-addr-file",
            "/tmp/r1",
            "--raft-peer",
            "2=@/tmp/r2=@/tmp/c2",
            "--raft-peer=3=127.0.0.1:5003",
            "--raft-compact-every",
            "16",
            "--no-raft-lease-reads",
            "--durability",
            "buffered",
        ])
        .unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(cli.durability, DurabilityArg::Buffered);
        let raft = cli.raft.expect("raft config");
        assert_eq!(raft.node_id, 1);
        assert!(!raft.lease_reads);
        assert_eq!(raft.compact_every, 16);
        assert_eq!(raft.peers.len(), 2);
        assert_eq!(raft.peers[0].id, 2);
        assert_eq!(raft.peers[0].raft_addr, "@/tmp/r2");
        assert_eq!(raft.peers[0].client_addr.as_deref(), Some("@/tmp/c2"));
        assert_eq!(raft.peers[1].client_addr, None);

        // Duplicate peer ID rejected.
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--node-id",
                "1",
                "--raft-peer",
                "1=127.0.0.1:5001"
            ])
            .is_err()
        );
        // Zero node ID rejected.
        assert!(parse(&["--blob-dir", "/tmp/b", "--node-id", "0"]).is_err());
        // Buffered durability without state-dir rejected.
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--node-id",
                "1",
                "--durability",
                "buffered"
            ])
            .is_err()
        );
        // Invalid lease margin rejected when lease reads enabled.
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--node-id",
                "1",
                "--raft-lease-margin-ms",
                "1"
            ])
            .is_err()
        );
    }

    #[test]
    fn parse_tls_all_or_nothing_and_roles() {
        // Missing required TLS flags fails closed.
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--tls-cert",
                "/tmp/c.pem"
            ])
            .is_err()
        );

        let ParseAction::Run(cli) = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--tls-cert",
            "/tmp/c.pem",
            "--tls-key",
            "/tmp/k.pem",
            "--tls-trust-bundle",
            "/tmp/ca.pem",
            "--tls-trust-domain",
            "rvisor.internal",
            "--tls-region",
            "us-west-2",
            "--tls-cluster",
            "vol-0",
            "--tls-client-roles",
            "worker,log",
        ])
        .unwrap() else {
            panic!("expected Run");
        };
        let tls = cli.tls.expect("tls config");
        assert_eq!(tls.trust_domain, "rvisor.internal");
        assert_eq!(tls.region, "us-west-2");
        assert_eq!(tls.cluster.as_deref(), Some("vol-0"));
        assert_eq!(
            tls.client_roles,
            vec![SvidRoleKind::Worker, SvidRoleKind::Log]
        );
        assert_eq!(tls.reload_interval_ms, DEFAULT_SVID_RELOAD_INTERVAL_MS);

        // Explicit --tls-reload-interval-ms (including 0 to disable) parses cleanly.
        let ParseAction::Run(cli_reload) = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--tls-cert",
            "/tmp/c.pem",
            "--tls-key",
            "/tmp/k.pem",
            "--tls-trust-bundle",
            "/tmp/ca.pem",
            "--tls-trust-domain",
            "rvisor.internal",
            "--tls-region",
            "us-west-2",
            "--tls-reload-interval-ms",
            "0",
        ])
        .unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(cli_reload.tls.expect("tls").reload_interval_ms, 0);

        // --tls-reload-interval-ms alone fails closed without required TLS flags.
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--tls-reload-interval-ms",
                "100"
            ])
            .is_err()
        );

        // Bad role name rejected.
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--tls-cert",
                "/tmp/c.pem",
                "--tls-key",
                "/tmp/k.pem",
                "--tls-trust-bundle",
                "/tmp/ca.pem",
                "--tls-trust-domain",
                "rvisor.internal",
                "--tls-region",
                "us-west-2",
                "--tls-client-roles",
                "unknown-role",
            ])
            .is_err()
        );
    }
}
