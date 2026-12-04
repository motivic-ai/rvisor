#![forbid(unsafe_code)]

//! Standalone replicated membership server (`rvisor-infra-membership`).
//!
//! Usage:
//! ```text
//! rvisor-infra-membership --listen <host:port> [--state-dir <dir>]
//!                         [--durability <memory|buffered|fdatasync>]
//!                         [--raft-node-id <u64>] [--raft-listen <host:port>]
//!                         [--raft-peer <id=host:port> ...]
//!                         [--raft-addr-file <path>] [--addr-file <path>]
//!                         [--region <region>]
//!                         [--tls-cert <pem> --tls-key <pem>
//!                          --tls-trust-bundle <pem>
//!                          --tls-trust-domain <domain>
//!                          [--tls-region <region>]]
//! ```

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::thread;

use rvisor_infra_log::raft::{BoundRaftNode, ClusterConfig, NodeId, RaftConfig, WalDurability};
use rvisor_infra_membership::{
    MembershipConfig, MembershipMtlsConfig, MembershipNode, MembershipServer,
    MembershipServerConfig, MembershipStateMachine,
};
use rvisor_infra_svid::{PemSvidReloader, SvidPemPaths, SvidRoleKind, load_svid_from_pem_files};
use rvisor_protocol::BINARY_VERSION_TAG;

#[derive(Clone, Debug, Eq, PartialEq)]
struct TlsCliConfig {
    cert: PathBuf,
    key: PathBuf,
    trust_bundle: PathBuf,
    trust_domain: String,
    region: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CliArgs {
    listen: SocketAddr,
    state_dir: Option<PathBuf>,
    durability: WalDurability,
    node_id: NodeId,
    raft_listen: SocketAddr,
    peers: Vec<(NodeId, SocketAddr)>,
    raft_addr_file: Option<PathBuf>,
    addr_file: Option<PathBuf>,
    region: Option<String>,
    tls: Option<TlsCliConfig>,
}

#[derive(Debug, Eq, PartialEq)]
enum ParseOutcome {
    Run(Box<CliArgs>),
    Help,
    Version,
}

fn version_string() -> String {
    format!("rvisor-infra-membership {BINARY_VERSION_TAG}")
}

fn usage() -> &'static str {
    "Usage: rvisor-infra-membership --listen <host:port> [--state-dir <dir>] \
     [--durability <memory|buffered|fdatasync>] \
     [--raft-node-id <u64>] [--raft-listen <host:port>] \
     [--raft-peer <id=host:port> ...] [--raft-addr-file <path>] \
     [--addr-file <path>] [--region <region>] \
     [--tls-cert <pem> --tls-key <pem> --tls-trust-bundle <pem> \
     --tls-trust-domain <domain> [--tls-region <region>]] [-V|--version] [-h|--help]\n\
     Aliases: --node-id (for --raft-node-id), --peer (for --raft-peer).\n\
     Note: --state-dir is required unless --durability memory is explicitly selected."
}

fn parse_raft_peer(raw: &str) -> Result<(NodeId, SocketAddr), String> {
    let Some((id_str, addr_str)) = raw.split_once('=') else {
        return Err(format!(
            "invalid --raft-peer '{raw}': expected <id=host:port>"
        ));
    };
    let id = id_str
        .parse::<NodeId>()
        .map_err(|e| format!("invalid --raft-peer node id '{id_str}': {e}"))?;
    if id == 0 {
        return Err("invalid --raft-peer node id '0': must be > 0".to_string());
    }
    let addr = addr_str
        .parse::<SocketAddr>()
        .map_err(|e| format!("invalid --raft-peer address '{addr_str}': {e}"))?;
    Ok((id, addr))
}

fn parse_durability(raw: &str) -> Result<WalDurability, String> {
    match raw {
        "memory" => Ok(WalDurability::InMemory),
        "buffered" => Ok(WalDurability::WriteOnly),
        "fdatasync" => Ok(WalDurability::Fdatasync),
        other => Err(format!(
            "invalid --durability '{other}': expected memory, buffered, or fdatasync"
        )),
    }
}

fn parse_args_from<I, S>(iter: I) -> Result<ParseOutcome, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let args: Vec<String> = iter.into_iter().map(Into::into).collect();
    let mut listen: Option<SocketAddr> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut durability = WalDurability::Fdatasync;
    let mut node_id: NodeId = 1;
    let mut raft_listen: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mut peers: Vec<(NodeId, SocketAddr)> = Vec::new();
    let mut raft_addr_file: Option<PathBuf> = None;
    let mut addr_file: Option<PathBuf> = None;
    let mut region: Option<String> = None;

    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut tls_trust_bundle: Option<PathBuf> = None;
    let mut tls_trust_domain: Option<String> = None;
    let mut tls_region: Option<String> = None;

    let mut i = 0usize;
    while i < args.len() {
        let raw = &args[i];
        match raw.as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "-V" | "--version" => return Ok(ParseOutcome::Version),
            _ => {}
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
                let val = next_val("a <host:port> value")?;
                let parsed = val
                    .parse::<SocketAddr>()
                    .map_err(|e| format!("invalid --listen '{val}': {e}"))?;
                listen = Some(parsed);
            }
            "--state-dir" => {
                let val = next_val("a <dir> value")?;
                if val.is_empty() {
                    return Err("--state-dir must be non-empty".to_string());
                }
                state_dir = Some(PathBuf::from(val));
            }
            "--durability" => {
                let val = next_val("a <memory|buffered|fdatasync> value")?;
                durability = parse_durability(&val)?;
            }
            "--raft-node-id" | "--node-id" => {
                let val = next_val("a <u64> value")?;
                let parsed = val
                    .parse::<NodeId>()
                    .map_err(|e| format!("invalid {flag} '{val}': {e}"))?;
                if parsed == 0 {
                    return Err(format!("invalid {flag} '0': must be > 0"));
                }
                node_id = parsed;
            }
            "--raft-listen" => {
                let val = next_val("a <host:port> value")?;
                raft_listen = val
                    .parse::<SocketAddr>()
                    .map_err(|e| format!("invalid --raft-listen '{val}': {e}"))?;
            }
            "--raft-peer" | "--peer" => {
                let val = next_val("an <id=host:port> value")?;
                peers.push(parse_raft_peer(&val)?);
            }
            "--raft-addr-file" => {
                let val = next_val("a <path> value")?;
                if val.is_empty() {
                    return Err("--raft-addr-file must be non-empty".to_string());
                }
                raft_addr_file = Some(PathBuf::from(val));
            }
            "--addr-file" => {
                let val = next_val("a <path> value")?;
                if val.is_empty() {
                    return Err("--addr-file must be non-empty".to_string());
                }
                addr_file = Some(PathBuf::from(val));
            }
            "--region" => {
                let val = next_val("a <region> value")?;
                if val.is_empty() {
                    return Err("--region must be non-empty".to_string());
                }
                region = Some(val);
            }
            "--tls-cert" => {
                let val = next_val("a <pem> path")?;
                tls_cert = Some(PathBuf::from(val));
            }
            "--tls-key" => {
                let val = next_val("a <pem> path")?;
                tls_key = Some(PathBuf::from(val));
            }
            "--tls-trust-bundle" => {
                let val = next_val("a <pem> path")?;
                tls_trust_bundle = Some(PathBuf::from(val));
            }
            "--tls-trust-domain" => {
                let val = next_val("a <domain> value")?;
                tls_trust_domain = Some(val);
            }
            "--tls-region" => {
                let val = next_val("a <region> value")?;
                tls_region = Some(val);
            }
            other => {
                return Err(format!("unknown argument: '{other}'\n{}", usage()));
            }
        }
        i += 1;
    }

    let listen = listen.ok_or_else(|| format!("missing required --listen\n{}", usage()))?;
    if durability != WalDurability::InMemory && state_dir.is_none() {
        return Err(format!(
            "missing required --state-dir (pass --durability memory to run without disk state)\n{}",
            usage()
        ));
    }

    if let (Some(reg), Some(treg)) = (&region, &tls_region)
        && reg != treg
    {
        return Err(format!(
            "conflicting --region '{reg}' and --tls-region '{treg}'"
        ));
    }

    // Check for duplicate --raft-peer node IDs.
    let mut seen_peers = BTreeMap::new();
    for &(peer_id, peer_addr) in &peers {
        if let Some(prev) = seen_peers.insert(peer_id, peer_addr) {
            return Err(format!(
                "duplicate --raft-peer entry for node id {peer_id} ({prev} and {peer_addr})"
            ));
        }
    }

    // All-or-nothing SVID mTLS 1.3 flag validation (fail closed on partial TLS config).
    let tls_present = tls_cert.is_some()
        || tls_key.is_some()
        || tls_trust_bundle.is_some()
        || tls_trust_domain.is_some()
        || tls_region.is_some();

    let effective_region = tls_region.clone().or_else(|| region.clone());

    let tls = if tls_present {
        let cert = tls_cert.ok_or_else(|| {
            "partial TLS flags: --tls-cert is required when any --tls-* flag is set".to_string()
        })?;
        let key = tls_key.ok_or_else(|| {
            "partial TLS flags: --tls-key is required when any --tls-* flag is set".to_string()
        })?;
        let trust_bundle = tls_trust_bundle.ok_or_else(|| {
            "partial TLS flags: --tls-trust-bundle is required when any --tls-* flag is set"
                .to_string()
        })?;
        let trust_domain = tls_trust_domain.ok_or_else(|| {
            "partial TLS flags: --tls-trust-domain is required when any --tls-* flag is set"
                .to_string()
        })?;
        let resolved_region = effective_region.clone().ok_or_else(|| {
            "partial TLS flags: --region (or --tls-region) is required when any --tls-* flag is set"
                .to_string()
        })?;
        if cert.as_os_str().is_empty()
            || key.as_os_str().is_empty()
            || trust_bundle.as_os_str().is_empty()
            || trust_domain.is_empty()
            || resolved_region.is_empty()
        {
            return Err("all --tls-* flag values must be non-empty".to_string());
        }
        Some(TlsCliConfig {
            cert,
            key,
            trust_bundle,
            trust_domain,
            region: resolved_region,
        })
    } else {
        None
    };

    Ok(ParseOutcome::Run(Box::new(CliArgs {
        listen,
        state_dir,
        durability,
        node_id,
        raft_listen,
        peers,
        raft_addr_file,
        addr_file,
        region: effective_region,
        tls,
    })))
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

fn build_cluster_config(
    node_id: NodeId,
    raft_bound_addr: SocketAddr,
    peers: &[(NodeId, SocketAddr)],
) -> Result<ClusterConfig, String> {
    let mut voters = BTreeMap::new();
    voters.insert(node_id, raft_bound_addr);
    for &(peer_id, peer_addr) in peers {
        if peer_id == node_id {
            if peer_addr != raft_bound_addr {
                return Err(format!(
                    "--raft-peer entry for self node {node_id} ({peer_addr}) does not match bound --raft-listen ({raft_bound_addr})"
                ));
            }
            continue;
        }
        voters.insert(peer_id, peer_addr);
    }
    ClusterConfig::try_voters_only(voters.into_iter().collect())
        .map_err(|e| format!("invalid Raft cluster config: {e}"))
}

fn run() -> Result<(), String> {
    let cli = match parse_args_from(env::args().skip(1))? {
        ParseOutcome::Help => {
            println!("{}", usage());
            return Ok(());
        }
        ParseOutcome::Version => {
            println!("{}", version_string());
            return Ok(());
        }
        ParseOutcome::Run(args) => *args,
    };

    if let Some(state_dir) = &cli.state_dir {
        fs::create_dir_all(state_dir).map_err(|e| {
            format!(
                "failed to create state directory {}: {e}",
                state_dir.display()
            )
        })?;
    }

    // Optional SVID mTLS 1.3 setup (fail closed before binding sockets).
    #[cfg(unix)]
    let mut _sighup_handle: Option<rvisor_infra_svid::PemSvidReloadHandle> = None;

    let mtls_config = if let Some(tls) = &cli.tls {
        let paths = SvidPemPaths::new(&tls.cert, &tls.key, &tls.trust_bundle, &tls.trust_domain);
        let loaded = load_svid_from_pem_files(&paths)
            .map_err(|e| format!("failed to load SVID PEM files: {e}"))?;

        let role = loaded.svid_id.role().map_err(|e| {
            format!(
                "leaf SVID '{}' does not carry a canonical rvisor role: {e}",
                loaded.svid_id
            )
        })?;
        if role.kind() != SvidRoleKind::Membership {
            return Err(format!(
                "leaf SVID '{}' has role {:?}, expected {:?}",
                loaded.svid_id,
                role.kind(),
                SvidRoleKind::Membership
            ));
        }
        if role.region() != tls.region {
            return Err(format!(
                "leaf SVID '{}' region '{}' does not match configured region '{}'",
                loaded.svid_id,
                role.region(),
                tls.region
            ));
        }

        let reloader = PemSvidReloader::from_loaded(paths, &loaded)
            .with_expected_role(SvidRoleKind::Membership);

        #[cfg(unix)]
        {
            let handle =
                rvisor_infra_svid::spawn_sighup_reloader_with_hook(reloader, |res| match res {
                    Ok(svid_id) => {
                        eprintln!("rvisor-infra-membership: reloaded SVID {svid_id}");
                    }
                    Err(err) => {
                        eprintln!("rvisor-infra-membership: SVID reload failed: {err}");
                    }
                })
                .map_err(|e| format!("failed to register SIGHUP SVID reloader: {e}"))?;
            _sighup_handle = Some(handle);
        }
        #[cfg(not(unix))]
        {
            let _ = reloader;
        }

        Some(MembershipMtlsConfig::from_rotating_stores(
            &tls.trust_domain,
            &tls.region,
            Arc::clone(&loaded.resolver),
            loaded.trust_bundle.clone(),
        ))
    } else {
        None
    };

    let (bound_raft, raft_peer_mtls) = if let Some(ref mtls) = mtls_config {
        let peer_mtls = mtls
            .build_raft_peer_mtls()
            .map_err(|e| format!("failed to configure Raft peer mTLS: {e}"))?;
        let bound: BoundRaftNode<MembershipStateMachine> =
            BoundRaftNode::bind_with_mtls(cli.raft_listen, peer_mtls.clone()).map_err(|e| {
                format!(
                    "failed to bind mTLS Raft listener on {}: {e}",
                    cli.raft_listen
                )
            })?;
        (bound, Some(peer_mtls))
    } else {
        let bound = MembershipNode::bind(cli.raft_listen)
            .map_err(|e| format!("failed to bind Raft listener on {}: {e}", cli.raft_listen))?;
        (bound, None)
    };

    if let Some(raft_addr_file) = &cli.raft_addr_file {
        write_addr_file_atomic(raft_addr_file, &bound_raft.addr.to_string()).map_err(|e| {
            format!(
                "failed to write raft addr file {}: {e}",
                raft_addr_file.display()
            )
        })?;
    }

    let cluster_cfg = build_cluster_config(cli.node_id, bound_raft.addr, &cli.peers)?;
    let mut raft_cfg = RaftConfig::new(
        cli.node_id,
        cluster_cfg,
        cli.durability,
        cli.state_dir.clone(),
    );
    if let Some(peer_mtls) = raft_peer_mtls {
        raft_cfg = raft_cfg.with_peer_mtls(peer_mtls);
    }

    let node = Arc::new(
        MembershipNode::spawn(MembershipConfig::default(), raft_cfg, Some(bound_raft))
            .map_err(|e| format!("failed to spawn membership node: {e}"))?,
    );

    let server = if let Some(mtls) = mtls_config {
        MembershipServer::bind_with_mtls(
            cli.listen,
            Arc::clone(&node),
            MembershipServerConfig::default(),
            mtls,
        )
        .map_err(|e| {
            format!(
                "failed to bind mTLS membership server on {}: {e}",
                cli.listen
            )
        })?
    } else {
        MembershipServer::bind(cli.listen, Arc::clone(&node))
            .map_err(|e| format!("failed to bind membership server on {}: {e}", cli.listen))?
    };

    let bound = server.local_addr();
    if let Some(addr_file) = &cli.addr_file {
        write_addr_file_atomic(addr_file, &bound.to_string())
            .map_err(|e| format!("failed to write addr file {}: {e}", addr_file.display()))?;
    }

    println!("listening={bound}");
    let _ = io::stdout().flush();

    loop {
        thread::park();
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("rvisor-infra-membership: {err}");
        process::exit(1);
    }
}

#[cfg(test)]
#[path = "main_test.rs"]
mod tests;
