#![forbid(unsafe_code)]

//! Standalone request log server (`rvisor-infra-log`), supporting both single-node
//! (`SharedShardLog`) and multi-node Raft (`ReplicatedShardLog`) modes, with optional
//! SPIFFE mTLS 1.3 and live `SIGHUP` + periodic SVID rotation.
//!
//! Usage:
//! ```text
//! rvisor-infra-log --listen <host:port> --state-dir <dir>
//!                  [--addr-file <path>] [--shard-id <u16>]
//!                  [--sync-mode <always|buffered>] [--leader-term <u64>]
//!                  [--raft-node-id <u64> --raft-listen <host:port>
//!                   --raft-peer <id>=<raft_host:port>[=<rpc_host:port>] ...
//!                   [--raft-addr-file <path>]]
//!                  [--tls-cert <pem> --tls-key <pem> --tls-trust-bundle <pem>
//!                   --tls-trust-domain <domain> --tls-region <region>
//!                   [--tls-shard <name>]]
//! ```

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftPeerMtlsConfig, ReplicatedShardLog,
    ShardStateMachine, WalDurability,
};
use rvisor_infra_log::{
    LogMtlsConfig, LogPeerRole, LogServer, ShardLog, ShardLogConfig, SharedShardLog, SyncMode,
};
use rvisor_infra_svid::{
    PemSvidReloader, SvidPemPaths, SvidRole, SvidRoleKind, load_svid_from_pem_files,
};
use rvisor_protocol::{BINARY_VERSION_TAG, LeaderTerm, ShardId};

#[cfg(unix)]
const PERIODIC_SVID_RELOAD_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Eq, PartialEq)]
struct TlsCliArgs {
    cert_path: PathBuf,
    key_path: PathBuf,
    trust_bundle_path: PathBuf,
    trust_domain: String,
    region: String,
    shard: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RaftPeerCliArg {
    node_id: NodeId,
    raft_addr: SocketAddr,
    rpc_addr: Option<SocketAddr>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RaftCliArgs {
    node_id: NodeId,
    listen: SocketAddr,
    peers: Vec<RaftPeerCliArg>,
    addr_file: Option<PathBuf>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CliArgs {
    listen: String,
    state_dir: PathBuf,
    addr_file: Option<PathBuf>,
    shard_id: ShardId,
    sync_mode: SyncMode,
    leader_term: LeaderTerm,
    tls: Option<TlsCliArgs>,
    raft: Option<RaftCliArgs>,
}

#[derive(Debug, Eq, PartialEq)]
enum ParseAction {
    Run(Box<CliArgs>),
    PrintHelp,
    PrintVersion,
}

fn version_string() -> String {
    format!("rvisor-infra-log {BINARY_VERSION_TAG}")
}

fn usage() -> &'static str {
    "Usage: rvisor-infra-log --listen <host:port> --state-dir <dir> \
     [--addr-file <path>] [--shard-id <u16>] [--sync-mode <always|buffered>] \
     [--leader-term <u64>] \
     [--raft-node-id <u64> --raft-listen <host:port> \
     --raft-peer <id>=<raft_host:port>[=<rpc_host:port>] ... [--raft-addr-file <path>]] \
     [--tls-cert <pem> --tls-key <pem> --tls-trust-bundle <pem> \
     --tls-trust-domain <domain> --tls-region <region> [--tls-shard <name>]] \
     [-h|--help] [-V|--version]\n\
     Note: --sync-mode always (default) fsyncs every record; --sync-mode buffered flushes every 25ms to page cache (non-fsynced, for benchmarks)."
}

fn parse_raft_peer(raw: &str) -> Result<RaftPeerCliArg, String> {
    let mut parts = raw.split('=');
    let Some(id_str) = parts.next() else {
        return Err(format!(
            "invalid --raft-peer '{raw}': expected <id>=<raft_host:port>[=<rpc_host:port>]"
        ));
    };
    let Some(raft_addr_str) = parts.next() else {
        return Err(format!(
            "invalid --raft-peer '{raw}': expected <id>=<raft_host:port>[=<rpc_host:port>]"
        ));
    };
    let rpc_addr_str = parts.next();
    if parts.next().is_some() {
        return Err(format!(
            "invalid --raft-peer '{raw}': too many '=' separators (expected <id>=<raft_host:port>[=<rpc_host:port>])"
        ));
    }

    if id_str.is_empty() {
        return Err(format!(
            "invalid --raft-peer '{raw}': node id must be non-empty"
        ));
    }
    let node_id = id_str
        .parse::<NodeId>()
        .map_err(|e| format!("invalid --raft-peer node id '{id_str}': {e}"))?;
    if node_id == 0 {
        return Err("invalid --raft-peer node id '0': must be >= 1".to_string());
    }

    if raft_addr_str.is_empty() {
        return Err(format!(
            "invalid --raft-peer '{raw}': raft address must be non-empty"
        ));
    }
    let raft_addr = raft_addr_str
        .parse::<SocketAddr>()
        .map_err(|e| format!("invalid --raft-peer raft address '{raft_addr_str}': {e}"))?;

    let rpc_addr = match rpc_addr_str {
        None => None,
        Some("") => {
            return Err(format!(
                "invalid --raft-peer '{raw}': rpc address must be non-empty when '=' is present"
            ));
        }
        Some(s) => Some(
            s.parse::<SocketAddr>()
                .map_err(|e| format!("invalid --raft-peer rpc address '{s}': {e}"))?,
        ),
    };

    Ok(RaftPeerCliArg {
        node_id,
        raft_addr,
        rpc_addr,
    })
}

fn parse_args_from(args: &[String]) -> Result<ParseAction, String> {
    let mut listen: Option<String> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut addr_file: Option<PathBuf> = None;
    let mut shard_id: ShardId = 0;
    let mut sync_mode = SyncMode::Always;
    let mut leader_term = LeaderTerm(1);
    let mut leader_term_explicit = false;

    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut tls_trust_bundle: Option<PathBuf> = None;
    let mut tls_trust_domain: Option<String> = None;
    let mut tls_region: Option<String> = None;
    let mut tls_shard: Option<String> = None;

    let mut raft_node_id: Option<NodeId> = None;
    let mut raft_listen: Option<SocketAddr> = None;
    let mut raft_peers: Vec<RaftPeerCliArg> = Vec::new();
    let mut raft_addr_file: Option<PathBuf> = None;

    let mut i = 0usize;
    while i < args.len() {
        let raw = &args[i];
        if raw == "-h" || raw == "--help" {
            return Ok(ParseAction::PrintHelp);
        }
        if raw == "-V" || raw == "--version" {
            return Ok(ParseAction::PrintVersion);
        }

        let (flag, inline_val) = match raw.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (raw.as_str(), None),
        };

        let mut next_val = |desc: &str| -> Result<String, String> {
            if let Some(v) = inline_val {
                return Ok(v.to_owned());
            }
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("{flag} requires {desc}"))
        };

        match flag {
            "--listen" => {
                listen = Some(next_val("a <host:port> value")?);
            }
            "--state-dir" => {
                state_dir = Some(PathBuf::from(next_val("a <dir> value")?));
            }
            "--addr-file" => {
                addr_file = Some(PathBuf::from(next_val("a <path> value")?));
            }
            "--shard-id" => {
                let raw_val = next_val("a <u16> value")?;
                shard_id = raw_val
                    .parse::<ShardId>()
                    .map_err(|e| format!("invalid --shard-id '{raw_val}': {e}"))?;
            }
            "--sync-mode" => {
                let raw_val = next_val("'always' or 'buffered'")?;
                sync_mode = match raw_val.as_str() {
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
                let raw_val = next_val("a <u64> value")?;
                let term = raw_val
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --leader-term '{raw_val}': {e}"))?;
                leader_term = LeaderTerm(term);
                leader_term_explicit = true;
            }
            "--raft-node-id" => {
                let raw_val = next_val("a <u64> value")?;
                let id = raw_val
                    .parse::<NodeId>()
                    .map_err(|e| format!("invalid --raft-node-id '{raw_val}': {e}"))?;
                if id == 0 {
                    return Err("invalid --raft-node-id '0': must be >= 1".to_string());
                }
                raft_node_id = Some(id);
            }
            "--raft-listen" => {
                let raw_val = next_val("a <host:port> value")?;
                let addr = raw_val
                    .parse::<SocketAddr>()
                    .map_err(|e| format!("invalid --raft-listen '{raw_val}': {e}"))?;
                raft_listen = Some(addr);
            }
            "--raft-peer" => {
                let raw_val = next_val("an <id>=<raft_host:port>[=<rpc_host:port>] value")?;
                raft_peers.push(parse_raft_peer(&raw_val)?);
            }
            "--raft-addr-file" => {
                let raw_val = next_val("a <path> value")?;
                if raw_val.is_empty() {
                    return Err("--raft-addr-file must be non-empty".to_string());
                }
                raft_addr_file = Some(PathBuf::from(raw_val));
            }
            "--tls-cert" => {
                tls_cert = Some(PathBuf::from(next_val("a <pem> path")?));
            }
            "--tls-key" => {
                tls_key = Some(PathBuf::from(next_val("a <pem> path")?));
            }
            "--tls-trust-bundle" => {
                tls_trust_bundle = Some(PathBuf::from(next_val("a <pem> path")?));
            }
            "--tls-trust-domain" => {
                tls_trust_domain = Some(next_val("a <domain> value")?);
            }
            "--tls-region" => {
                tls_region = Some(next_val("a <region> value")?);
            }
            "--tls-shard" => {
                let val = next_val("a <name> value")?;
                if val.is_empty() {
                    return Err("--tls-shard must be non-empty".to_string());
                }
                tls_shard = Some(val);
            }
            other => {
                return Err(format!("unknown argument: '{other}'\n{}", usage()));
            }
        }
        i += 1;
    }

    let listen = listen.ok_or_else(|| format!("missing required --listen\n{}", usage()))?;
    let state_dir =
        state_dir.ok_or_else(|| format!("missing required --state-dir\n{}", usage()))?;

    let any_raft = raft_node_id.is_some()
        || raft_listen.is_some()
        || !raft_peers.is_empty()
        || raft_addr_file.is_some();

    let raft = if any_raft {
        if leader_term_explicit {
            return Err(
                "--leader-term is only valid in single-node mode and cannot be combined with --raft-* flags"
                    .to_string(),
            );
        }
        let node_id = raft_node_id.ok_or_else(|| {
            "partial Raft configuration: missing --raft-node-id (all of --raft-node-id, --raft-listen, and at least one --raft-peer are required)".to_string()
        })?;
        let raft_listen = raft_listen.ok_or_else(|| {
            "partial Raft configuration: missing --raft-listen (all of --raft-node-id, --raft-listen, and at least one --raft-peer are required)".to_string()
        })?;
        if raft_peers.is_empty() {
            return Err(
                "partial Raft configuration: at least one --raft-peer is required (all of --raft-node-id, --raft-listen, and at least one --raft-peer are required)".to_string(),
            );
        }

        let mut seen_peers: BTreeMap<NodeId, SocketAddr> = BTreeMap::new();
        for peer in &raft_peers {
            if let Some(prev) = seen_peers.insert(peer.node_id, peer.raft_addr) {
                return Err(format!(
                    "duplicate --raft-peer for node id {} ({prev} and {})",
                    peer.node_id, peer.raft_addr
                ));
            }
            if peer.node_id == node_id && raft_listen.port() != 0 && peer.raft_addr != raft_listen {
                return Err(format!(
                    "--raft-peer entry for self node {node_id} ({}) does not match --raft-listen ({raft_listen})",
                    peer.raft_addr
                ));
            }
        }

        Some(RaftCliArgs {
            node_id,
            listen: raft_listen,
            peers: raft_peers,
            addr_file: raft_addr_file,
        })
    } else {
        None
    };

    let any_required_tls = tls_cert.is_some()
        || tls_key.is_some()
        || tls_trust_bundle.is_some()
        || tls_trust_domain.is_some()
        || tls_region.is_some();

    let tls = if any_required_tls {
        let cert_path = tls_cert.ok_or_else(|| {
            "partial TLS configuration: missing --tls-cert (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_string()
        })?;
        let key_path = tls_key.ok_or_else(|| {
            "partial TLS configuration: missing --tls-key (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_string()
        })?;
        let trust_bundle_path = tls_trust_bundle.ok_or_else(|| {
            "partial TLS configuration: missing --tls-trust-bundle (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_string()
        })?;
        let trust_domain = tls_trust_domain.ok_or_else(|| {
            "partial TLS configuration: missing --tls-trust-domain (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_string()
        })?;
        let region = tls_region.ok_or_else(|| {
            "partial TLS configuration: missing --tls-region (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_string()
        })?;
        if region.is_empty() {
            return Err("--tls-region must be non-empty".to_string());
        }
        let shard = tls_shard.unwrap_or_else(|| format!("shard-{shard_id}"));
        Some(TlsCliArgs {
            cert_path,
            key_path,
            trust_bundle_path,
            trust_domain,
            region,
            shard,
        })
    } else if tls_shard.is_some() {
        return Err(
            "--tls-shard requires --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, and --tls-region"
                .to_string(),
        );
    } else {
        None
    };

    Ok(ParseAction::Run(Box::new(CliArgs {
        listen,
        state_dir,
        addr_file,
        shard_id,
        sync_mode,
        leader_term,
        tls,
        raft,
    })))
}

fn build_cluster_config(
    node_id: NodeId,
    bound_raft_addr: SocketAddr,
    peers: &[RaftPeerCliArg],
) -> Result<ClusterConfig, String> {
    let mut voters = BTreeMap::new();
    voters.insert(node_id, bound_raft_addr);
    for peer in peers {
        if peer.node_id == node_id {
            if peer.raft_addr != bound_raft_addr {
                return Err(format!(
                    "--raft-peer entry for self node {node_id} ({}) does not match bound --raft-listen ({bound_raft_addr})",
                    peer.raft_addr
                ));
            }
            continue;
        }
        voters.insert(peer.node_id, peer.raft_addr);
    }
    ClusterConfig::try_voters_only(voters.into_iter().collect())
        .map_err(|e| format!("invalid Raft cluster config: {e}"))
}

fn build_peer_rpc_addrs(peers: &[RaftPeerCliArg]) -> HashMap<NodeId, SocketAddr> {
    peers
        .iter()
        .filter_map(|p| p.rpc_addr.map(|addr| (p.node_id, addr)))
        .collect()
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

fn validate_log_leaf_svid(
    svid_id: &rvisor_infra_svid::SvidId,
    expected_region: &str,
    expected_shard: &str,
) -> Result<(), String> {
    match svid_id.role() {
        Ok(SvidRole::Log { region, shard, .. }) => {
            if region != expected_region {
                return Err(format!(
                    "loaded leaf SVID {svid_id} has region {region:?}, expected {expected_region:?}"
                ));
            }
            if shard != expected_shard {
                return Err(format!(
                    "loaded leaf SVID {svid_id} has shard {shard:?}, expected {expected_shard:?}"
                ));
            }
            Ok(())
        }
        Ok(other) => Err(format!(
            "loaded leaf SVID {svid_id} has role {:?}, expected {:?}",
            other.kind(),
            SvidRoleKind::Log
        )),
        Err(err) => Err(format!(
            "loaded leaf SVID {svid_id} has invalid SPIFFE role: {err}"
        )),
    }
}

fn load_and_build_mtls(tls: &TlsCliArgs) -> Result<(LogMtlsConfig, PemSvidReloader), String> {
    let paths = SvidPemPaths::new(
        &tls.cert_path,
        &tls.key_path,
        &tls.trust_bundle_path,
        &tls.trust_domain,
    );
    let loaded = load_svid_from_pem_files(&paths)
        .map_err(|e| format!("failed to load mTLS SVID PEM files: {e}"))?;

    validate_log_leaf_svid(&loaded.svid_id, &tls.region, &tls.shard)?;

    let expected_region = tls.region.clone();
    let expected_shard = tls.shard.clone();
    let reloader = PemSvidReloader::from_loaded(paths, &loaded)
        .with_expected_role(SvidRoleKind::Log)
        .with_validator(move |leaf, _bundle| {
            validate_log_leaf_svid(&leaf.svid_id, &expected_region, &expected_shard)
        });
    let mtls_config = LogMtlsConfig::from_rotating_stores(
        &tls.trust_domain,
        &tls.region,
        Arc::clone(reloader.resolver()),
        reloader.trust_bundle().clone(),
    )
    .with_expected_shard(&tls.shard)
    .with_allowed_roles(LogPeerRole::control_plane());

    Ok((mtls_config, reloader))
}

#[cfg(unix)]
fn register_shutdown_signals(stop: &Arc<AtomicBool>) -> io::Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM};

    for sig in [SIGINT, SIGTERM] {
        signal_hook::flag::register_conditional_shutdown(sig, 1, Arc::clone(stop))
            .and_then(|_| signal_hook::flag::register(sig, Arc::clone(stop)))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn register_shutdown_signals(_stop: &Arc<AtomicBool>) -> io::Result<()> {
    Ok(())
}

fn run() -> Result<(), String> {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    let cli = match parse_args_from(&raw_args)? {
        ParseAction::PrintHelp => {
            println!("{}", usage());
            return Ok(());
        }
        ParseAction::PrintVersion => {
            println!("{}", version_string());
            return Ok(());
        }
        ParseAction::Run(cli) => cli,
    };

    let stop = Arc::new(AtomicBool::new(false));
    register_shutdown_signals(&stop)
        .map_err(|e| format!("failed to register shutdown signal handlers: {e}"))?;

    #[cfg(unix)]
    let mut reload_handle: Option<rvisor_infra_svid::PemSvidReloadHandle> = None;

    let mtls_config = if let Some(ref tls) = cli.tls {
        let (mtls_config, reloader) = load_and_build_mtls(tls)?;

        #[cfg(unix)]
        {
            let handle = rvisor_infra_svid::spawn_pem_reloader(
                reloader,
                Some(PERIODIC_SVID_RELOAD_INTERVAL),
                |trigger, res| match res {
                    Ok(rvisor_infra_svid::PemReloadOutcome::Swapped(svid_id)) => {
                        eprintln!("rvisor-infra-log: {trigger:?} reloaded SVID {svid_id}");
                    }
                    Ok(rvisor_infra_svid::PemReloadOutcome::Unchanged) => {}
                    Err(err) => {
                        eprintln!("rvisor-infra-log: {trigger:?} SVID reload failed: {err}");
                    }
                },
            )
            .map_err(|e| format!("failed to register SVID PEM reloader: {e}"))?;
            reload_handle = Some(handle);
        }
        #[cfg(not(unix))]
        let _ = reloader;

        Some(mtls_config)
    } else {
        None
    };

    if let Some(ref raft_cli) = cli.raft {
        fs::create_dir_all(&cli.state_dir).map_err(|e| {
            format!(
                "failed to create state directory {}: {e}",
                cli.state_dir.display()
            )
        })?;

        let (bound_raft, peer_mtls): (
            BoundRaftNode<ShardStateMachine>,
            Option<RaftPeerMtlsConfig>,
        ) = if let Some(ref mtls) = mtls_config {
            let raft_log_mtls = mtls
                .clone()
                .with_allowed_roles(LogPeerRole::raft_peers_only());
            let peer_mtls = RaftPeerMtlsConfig::from_log_mtls(&raft_log_mtls)
                .map_err(|e| format!("failed to build Raft peer mTLS config: {e}"))?;
            let bound =
                BoundRaftNode::bind_with_mtls(raft_cli.listen, peer_mtls.clone()).map_err(|e| {
                    format!("failed to bind mTLS Raft listener {}: {e}", raft_cli.listen)
                })?;
            (bound, Some(peer_mtls))
        } else {
            let bound = BoundRaftNode::bind(raft_cli.listen)
                .map_err(|e| format!("failed to bind Raft listener {}: {e}", raft_cli.listen))?;
            (bound, None)
        };

        let raft_bound = bound_raft.addr;
        let cluster_cfg = build_cluster_config(raft_cli.node_id, raft_bound, &raft_cli.peers)?;
        let durability = match cli.sync_mode {
            SyncMode::Always => WalDurability::Fdatasync,
            SyncMode::Buffered => WalDurability::WriteOnly,
        };
        let mut raft_cfg = RaftConfig::new(
            raft_cli.node_id,
            cluster_cfg,
            durability,
            Some(cli.state_dir.clone()),
        );
        if let Some(peer_mtls) = peer_mtls {
            raft_cfg = raft_cfg.with_peer_mtls(peer_mtls);
        }

        let replicated = Arc::new(
            ReplicatedShardLog::spawn(cli.shard_id, raft_cfg, Some(bound_raft))
                .map_err(|e| format!("failed to spawn replicated shard log: {e}"))?,
        );
        let peer_rpc_addrs = build_peer_rpc_addrs(&raft_cli.peers);

        let mut server = if let Some(mtls) = mtls_config {
            LogServer::bind_replicated_with_mtls(
                &cli.listen,
                Arc::clone(&replicated),
                peer_rpc_addrs,
                mtls,
            )
            .map_err(|e| format!("failed to bind mTLS {}: {e}", cli.listen))?
        } else {
            LogServer::bind_replicated(&cli.listen, Arc::clone(&replicated), peer_rpc_addrs)
                .map_err(|e| format!("failed to bind {}: {e}", cli.listen))?
        };

        let bound = server.local_addr();
        if let Some(raft_addr_file) = &raft_cli.addr_file {
            write_addr_file_atomic(raft_addr_file, &raft_bound.to_string()).map_err(|e| {
                format!(
                    "failed to write raft addr file {}: {e}",
                    raft_addr_file.display()
                )
            })?;
        }
        if let Some(addr_file) = &cli.addr_file {
            write_addr_file_atomic(addr_file, &bound.to_string())
                .map_err(|e| format!("failed to write addr file {}: {e}", addr_file.display()))?;
        }

        println!("listening={bound}");
        println!("raft_listening={raft_bound}");
        let _ = io::stdout().flush();

        while !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(25));
        }

        server.shutdown();
        replicated.shutdown();
        #[cfg(unix)]
        drop(reload_handle);
        return Ok(());
    }

    let mut cfg = ShardLogConfig::persistent(&cli.state_dir, cli.shard_id, cli.leader_term);
    cfg.sync_mode = cli.sync_mode;

    let log =
        ShardLog::open_with_config(cfg).map_err(|e| format!("failed to open shard log: {e}"))?;
    let shared = SharedShardLog::new(log);

    let mut server = if let Some(mtls) = mtls_config {
        LogServer::bind_with_mtls(&cli.listen, shared.clone(), mtls)
            .map_err(|e| format!("failed to bind mTLS {}: {e}", cli.listen))?
    } else {
        LogServer::bind(&cli.listen, shared.clone())
            .map_err(|e| format!("failed to bind {}: {e}", cli.listen))?
    };

    let bound = server.local_addr();

    if let Some(addr_file) = &cli.addr_file {
        write_addr_file_atomic(addr_file, &bound.to_string())
            .map_err(|e| format!("failed to write addr file {}: {e}", addr_file.display()))?;
    }

    println!("listening={bound}");
    let _ = io::stdout().flush();

    while !stop.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(25));
        if cli.sync_mode == SyncMode::Buffered {
            let _ = shared.flush();
        }
    }

    server.shutdown();
    #[cfg(unix)]
    drop(reload_handle);
    Ok(())
}

fn main() {
    if let Err(err) = run() {
        eprintln!("rvisor-infra-log: {err}");
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn parse_plaintext_args() {
        let parsed = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/log-state",
            "--shard-id",
            "7",
            "--sync-mode",
            "buffered",
            "--leader-term",
            "4",
        ]))
        .expect("parse plaintext");

        assert_eq!(
            parsed,
            ParseAction::Run(Box::new(CliArgs {
                listen: "127.0.0.1:0".into(),
                state_dir: PathBuf::from("/tmp/log-state"),
                addr_file: None,
                shard_id: 7,
                sync_mode: SyncMode::Buffered,
                leader_term: LeaderTerm(4),
                tls: None,
                raft: None,
            }))
        );
    }

    #[test]
    fn parse_tls_args_defaults_shard_from_shard_id() {
        let parsed = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/log-state",
            "--shard-id",
            "3",
            "--tls-cert",
            "/etc/rvisor/log.crt",
            "--tls-key",
            "/etc/rvisor/log.key",
            "--tls-trust-bundle",
            "/etc/rvisor/bundle.pem",
            "--tls-trust-domain",
            "rvisor.internal",
            "--tls-region",
            "us-east-1",
        ]))
        .expect("parse tls");

        assert_eq!(
            parsed,
            ParseAction::Run(Box::new(CliArgs {
                listen: "127.0.0.1:0".into(),
                state_dir: PathBuf::from("/tmp/log-state"),
                addr_file: None,
                shard_id: 3,
                sync_mode: SyncMode::Always,
                leader_term: LeaderTerm(1),
                tls: Some(TlsCliArgs {
                    cert_path: PathBuf::from("/etc/rvisor/log.crt"),
                    key_path: PathBuf::from("/etc/rvisor/log.key"),
                    trust_bundle_path: PathBuf::from("/etc/rvisor/bundle.pem"),
                    trust_domain: "rvisor.internal".into(),
                    region: "us-east-1".into(),
                    shard: "shard-3".into(),
                }),
                raft: None,
            }))
        );
    }

    #[test]
    fn parse_tls_args_with_explicit_shard() {
        let parsed = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/log-state",
            "--shard-id",
            "3",
            "--tls-cert",
            "/etc/rvisor/log.crt",
            "--tls-key",
            "/etc/rvisor/log.key",
            "--tls-trust-bundle",
            "/etc/rvisor/bundle.pem",
            "--tls-trust-domain",
            "rvisor.internal",
            "--tls-region",
            "us-east-1",
            "--tls-shard",
            "custom-shard",
        ]))
        .expect("parse tls with explicit shard");

        match parsed {
            ParseAction::Run(cli) => {
                assert_eq!(cli.tls.expect("tls").shard, "custom-shard");
            }
            ParseAction::PrintHelp | ParseAction::PrintVersion => panic!("unexpected help/version"),
        }
    }

    #[test]
    fn parse_rejects_partial_tls_flags() {
        let err = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/log-state",
            "--tls-cert",
            "/etc/rvisor/log.crt",
            "--tls-key",
            "/etc/rvisor/log.key",
        ]))
        .expect_err("partial tls flags must fail closed");
        assert!(err.contains("partial TLS configuration"), "err={err}");
    }

    #[test]
    fn parse_rejects_tls_shard_without_tls_flags() {
        let err = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/log-state",
            "--tls-shard",
            "shard-0",
        ]))
        .expect_err("--tls-shard without --tls-* must fail closed");
        assert!(err.contains("--tls-shard requires"), "err={err}");
    }

    #[test]
    fn parse_help_and_version_flags() {
        assert_eq!(parse_args_from(&s(&["-h"])), Ok(ParseAction::PrintHelp));
        assert_eq!(parse_args_from(&s(&["--help"])), Ok(ParseAction::PrintHelp));
        assert_eq!(parse_args_from(&s(&["-V"])), Ok(ParseAction::PrintVersion));
        assert_eq!(
            parse_args_from(&s(&["--version"])),
            Ok(ParseAction::PrintVersion)
        );
        assert_eq!(
            version_string(),
            format!("rvisor-infra-log {BINARY_VERSION_TAG}")
        );
    }

    #[test]
    fn parse_equals_syntax_for_all_value_flags() {
        let parsed = parse_args_from(&s(&[
            "--listen=127.0.0.1:0",
            "--state-dir=/tmp/log-state",
            "--addr-file=/tmp/log.addr",
            "--shard-id=5",
            "--sync-mode=buffered",
            "--leader-term=9",
        ]))
        .expect("parse --flag=value syntax");
        assert_eq!(
            parsed,
            ParseAction::Run(Box::new(CliArgs {
                listen: "127.0.0.1:0".into(),
                state_dir: PathBuf::from("/tmp/log-state"),
                addr_file: Some(PathBuf::from("/tmp/log.addr")),
                shard_id: 5,
                sync_mode: SyncMode::Buffered,
                leader_term: LeaderTerm(9),
                tls: None,
                raft: None,
            }))
        );
    }

    #[test]
    fn parse_raft_args_with_optional_rpc_addrs_and_tls() {
        let parsed = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:8001",
            "--state-dir",
            "/tmp/log-raft-1",
            "--shard-id",
            "2",
            "--raft-node-id",
            "1",
            "--raft-listen",
            "127.0.0.1:7001",
            "--raft-peer",
            "1=127.0.0.1:7001=127.0.0.1:8001",
            "--raft-peer=2=127.0.0.1:7002=127.0.0.1:8002",
            "--raft-peer",
            "3=127.0.0.1:7003",
            "--raft-addr-file",
            "/tmp/raft.addr",
            "--tls-cert",
            "/etc/rvisor/log.crt",
            "--tls-key",
            "/etc/rvisor/log.key",
            "--tls-trust-bundle",
            "/etc/rvisor/bundle.pem",
            "--tls-trust-domain",
            "rvisor.internal",
            "--tls-region",
            "us-west",
        ]))
        .expect("parse raft + tls args");

        let ParseAction::Run(cli) = parsed else {
            panic!("expected Run");
        };
        let raft = cli.raft.expect("raft config");
        assert_eq!(raft.node_id, 1);
        assert_eq!(raft.listen, "127.0.0.1:7001".parse::<SocketAddr>().unwrap());
        assert_eq!(raft.addr_file, Some(PathBuf::from("/tmp/raft.addr")));
        assert_eq!(
            raft.peers,
            vec![
                RaftPeerCliArg {
                    node_id: 1,
                    raft_addr: "127.0.0.1:7001".parse().unwrap(),
                    rpc_addr: Some("127.0.0.1:8001".parse().unwrap()),
                },
                RaftPeerCliArg {
                    node_id: 2,
                    raft_addr: "127.0.0.1:7002".parse().unwrap(),
                    rpc_addr: Some("127.0.0.1:8002".parse().unwrap()),
                },
                RaftPeerCliArg {
                    node_id: 3,
                    raft_addr: "127.0.0.1:7003".parse().unwrap(),
                    rpc_addr: None,
                },
            ]
        );
        let tls = cli.tls.expect("tls config");
        assert_eq!(tls.shard, "shard-2");
    }

    #[test]
    fn parse_rejects_partial_raft_flags() {
        for (name, extra) in [
            ("node_id_only", vec!["--raft-node-id", "1"]),
            ("listen_only", vec!["--raft-listen", "127.0.0.1:7001"]),
            ("peer_only", vec!["--raft-peer", "1=127.0.0.1:7001"]),
            ("addr_file_only", vec!["--raft-addr-file", "/tmp/raft.addr"]),
            (
                "missing_peers",
                vec!["--raft-node-id", "1", "--raft-listen", "127.0.0.1:7001"],
            ),
            (
                "missing_listen",
                vec!["--raft-node-id", "1", "--raft-peer", "1=127.0.0.1:7001"],
            ),
            (
                "missing_node_id",
                vec![
                    "--raft-listen",
                    "127.0.0.1:7001",
                    "--raft-peer",
                    "1=127.0.0.1:7001",
                ],
            ),
        ] {
            let mut argv = vec!["--listen", "127.0.0.1:0", "--state-dir", "/tmp/log-state"];
            argv.extend(extra);
            let err = parse_args_from(&s(&argv)).expect_err(&format!(
                "case {name} must fail closed on partial raft flags"
            ));
            assert!(
                err.contains("partial Raft configuration"),
                "case {name}: err={err}"
            );
        }
    }

    #[test]
    fn parse_rejects_raft_node_id_zero_and_peer_id_zero() {
        let err = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/log-state",
            "--raft-node-id",
            "0",
            "--raft-listen",
            "127.0.0.1:7001",
            "--raft-peer",
            "1=127.0.0.1:7001",
        ]))
        .expect_err("node id 0 must fail");
        assert!(err.contains("must be >= 1"), "err={err}");

        let err = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/log-state",
            "--raft-node-id",
            "1",
            "--raft-listen",
            "127.0.0.1:7001",
            "--raft-peer",
            "0=127.0.0.1:7001",
        ]))
        .expect_err("peer id 0 must fail");
        assert!(err.contains("must be >= 1"), "err={err}");
    }

    #[test]
    fn parse_rejects_duplicate_raft_peer_ids() {
        let err = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/log-state",
            "--raft-node-id",
            "1",
            "--raft-listen",
            "127.0.0.1:7001",
            "--raft-peer",
            "2=127.0.0.1:7002",
            "--raft-peer",
            "2=127.0.0.1:7003",
        ]))
        .expect_err("duplicate peer id must fail");
        assert!(err.contains("duplicate --raft-peer"), "err={err}");
    }

    #[test]
    fn parse_rejects_malformed_raft_peer() {
        for bad in [
            "1",
            "=127.0.0.1:7001",
            "1=",
            "1=not-an-addr",
            "1=127.0.0.1:7001=",
            "1=127.0.0.1:7001=bad-rpc",
            "1=127.0.0.1:7001=127.0.0.1:8001=extra",
            "abc=127.0.0.1:7001",
        ] {
            let err = parse_args_from(&s(&[
                "--listen",
                "127.0.0.1:0",
                "--state-dir",
                "/tmp/log-state",
                "--raft-node-id",
                "1",
                "--raft-listen",
                "127.0.0.1:7001",
                "--raft-peer",
                bad,
            ]))
            .expect_err(&format!("malformed peer '{bad}' must fail"));
            assert!(err.contains("invalid --raft-peer"), "bad='{bad}' err={err}");
        }
    }

    #[test]
    fn parse_rejects_self_peer_addr_mismatch() {
        let err = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/log-state",
            "--raft-node-id",
            "1",
            "--raft-listen",
            "127.0.0.1:7001",
            "--raft-peer",
            "1=127.0.0.1:7999",
        ]))
        .expect_err("mismatched self peer addr must fail");
        assert!(err.contains("does not match --raft-listen"), "err={err}");
    }

    #[test]
    fn parse_rejects_leader_term_with_raft_flags() {
        let err = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/log-state",
            "--leader-term",
            "5",
            "--raft-node-id",
            "1",
            "--raft-listen",
            "127.0.0.1:7001",
            "--raft-peer",
            "1=127.0.0.1:7001",
        ]))
        .expect_err("--leader-term with --raft-* must fail closed");
        assert!(err.contains("--leader-term"), "err={err}");
    }
}
