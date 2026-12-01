#![forbid(unsafe_code)]

//! Standalone replicated membership server (`rvisor-infra-membership`).
//!
//! Usage:
//! ```text
//! rvisor-infra-membership --listen <host:port> --state-dir <dir>
//!                         [--node-id <u64>] [--raft-listen <host:port>]
//!                         [--peer <id=host:port> ...] [--addr-file <path>]
//!                         [--tls-cert <pem> --tls-key <pem>
//!                          --tls-trust-bundle <pem>
//!                          --tls-trust-domain <domain>
//!                          --tls-region <region>]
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
    state_dir: PathBuf,
    node_id: NodeId,
    raft_listen: SocketAddr,
    peers: Vec<(NodeId, SocketAddr)>,
    addr_file: Option<PathBuf>,
    tls: Option<TlsCliConfig>,
}

enum ParseOutcome {
    Run(Box<CliArgs>),
    Help,
}

fn usage() -> &'static str {
    "Usage: rvisor-infra-membership --listen <host:port> --state-dir <dir> \
     [--node-id <u64>] [--raft-listen <host:port>] [--peer <id=host:port> ...] \
     [--addr-file <path>] \
     [--tls-cert <pem> --tls-key <pem> --tls-trust-bundle <pem> \
     --tls-trust-domain <domain> --tls-region <region>]"
}

fn parse_peer(raw: &str) -> Result<(NodeId, SocketAddr), String> {
    let Some((id_str, addr_str)) = raw.split_once('=') else {
        return Err(format!("invalid --peer '{raw}': expected <id=host:port>"));
    };
    let id = id_str
        .parse::<NodeId>()
        .map_err(|e| format!("invalid --peer node id '{id_str}': {e}"))?;
    if id == 0 {
        return Err("invalid --peer node id '0': must be > 0".to_string());
    }
    let addr = addr_str
        .parse::<SocketAddr>()
        .map_err(|e| format!("invalid --peer address '{addr_str}': {e}"))?;
    Ok((id, addr))
}

fn parse_args_from<I, S>(iter: I) -> Result<ParseOutcome, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut args = iter.into_iter().map(Into::into);
    let mut listen: Option<SocketAddr> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut node_id: NodeId = 1;
    let mut raft_listen: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mut peers: Vec<(NodeId, SocketAddr)> = Vec::new();
    let mut addr_file: Option<PathBuf> = None;

    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut tls_trust_bundle: Option<PathBuf> = None;
    let mut tls_trust_domain: Option<String> = None;
    let mut tls_region: Option<String> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "--listen" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--listen requires a <host:port> value".to_string())?;
                let parsed = raw
                    .parse::<SocketAddr>()
                    .map_err(|e| format!("invalid --listen '{raw}': {e}"))?;
                listen = Some(parsed);
            }
            "--state-dir" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--state-dir requires a <dir> value".to_string())?;
                if raw.is_empty() {
                    return Err("--state-dir must be non-empty".to_string());
                }
                state_dir = Some(PathBuf::from(raw));
            }
            "--node-id" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--node-id requires a <u64> value".to_string())?;
                let parsed = raw
                    .parse::<NodeId>()
                    .map_err(|e| format!("invalid --node-id '{raw}': {e}"))?;
                if parsed == 0 {
                    return Err("invalid --node-id '0': must be > 0".to_string());
                }
                node_id = parsed;
            }
            "--raft-listen" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--raft-listen requires a <host:port> value".to_string())?;
                raft_listen = raw
                    .parse::<SocketAddr>()
                    .map_err(|e| format!("invalid --raft-listen '{raw}': {e}"))?;
            }
            "--peer" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--peer requires an <id=host:port> value".to_string())?;
                peers.push(parse_peer(&raw)?);
            }
            "--addr-file" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--addr-file requires a <path> value".to_string())?;
                if raw.is_empty() {
                    return Err("--addr-file must be non-empty".to_string());
                }
                addr_file = Some(PathBuf::from(raw));
            }
            "--tls-cert" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--tls-cert requires a <pem> path".to_string())?;
                tls_cert = Some(PathBuf::from(raw));
            }
            "--tls-key" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--tls-key requires a <pem> path".to_string())?;
                tls_key = Some(PathBuf::from(raw));
            }
            "--tls-trust-bundle" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--tls-trust-bundle requires a <pem> path".to_string())?;
                tls_trust_bundle = Some(PathBuf::from(raw));
            }
            "--tls-trust-domain" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--tls-trust-domain requires a <domain> value".to_string())?;
                tls_trust_domain = Some(raw);
            }
            "--tls-region" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--tls-region requires a <region> value".to_string())?;
                tls_region = Some(raw);
            }
            other => {
                return Err(format!("unknown argument: '{other}'\n{}", usage()));
            }
        }
    }

    let listen = listen.ok_or_else(|| format!("missing required --listen\n{}", usage()))?;
    let state_dir =
        state_dir.ok_or_else(|| format!("missing required --state-dir\n{}", usage()))?;

    // Check for duplicate --peer node IDs.
    let mut seen_peers = BTreeMap::new();
    for &(peer_id, peer_addr) in &peers {
        if let Some(prev) = seen_peers.insert(peer_id, peer_addr) {
            return Err(format!(
                "duplicate --peer entry for node id {peer_id} ({prev} and {peer_addr})"
            ));
        }
    }

    // All-or-nothing SVID mTLS 1.3 flag validation (fail closed on partial TLS config).
    let tls_present = tls_cert.is_some()
        || tls_key.is_some()
        || tls_trust_bundle.is_some()
        || tls_trust_domain.is_some()
        || tls_region.is_some();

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
        let region = tls_region.ok_or_else(|| {
            "partial TLS flags: --tls-region is required when any --tls-* flag is set".to_string()
        })?;
        if cert.as_os_str().is_empty()
            || key.as_os_str().is_empty()
            || trust_bundle.as_os_str().is_empty()
            || trust_domain.is_empty()
            || region.is_empty()
        {
            return Err("all --tls-* flag values must be non-empty".to_string());
        }
        Some(TlsCliConfig {
            cert,
            key,
            trust_bundle,
            trust_domain,
            region,
        })
    } else {
        None
    };

    Ok(ParseOutcome::Run(Box::new(CliArgs {
        listen,
        state_dir,
        node_id,
        raft_listen,
        peers,
        addr_file,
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
                    "--peer entry for self node {node_id} ({peer_addr}) does not match bound --raft-listen ({raft_bound_addr})"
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
        ParseOutcome::Run(args) => *args,
    };

    fs::create_dir_all(&cli.state_dir).map_err(|e| {
        format!(
            "failed to create state directory {}: {e}",
            cli.state_dir.display()
        )
    })?;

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
                "leaf SVID '{}' region '{}' does not match --tls-region '{}'",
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

    let cluster_cfg = build_cluster_config(cli.node_id, bound_raft.addr, &cli.peers)?;
    let mut raft_cfg = RaftConfig::new(
        cli.node_id,
        cluster_cfg,
        WalDurability::Fdatasync,
        Some(cli.state_dir.clone()),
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
mod tests {
    use super::*;

    #[test]
    fn parse_plaintext_defaults() {
        let ParseOutcome::Run(cli) =
            parse_args_from(["--listen", "127.0.0.1:0", "--state-dir", "/tmp/mem-state"]).unwrap()
        else {
            panic!("expected Run");
        };
        assert_eq!(cli.listen, "127.0.0.1:0".parse::<SocketAddr>().unwrap());
        assert_eq!(cli.state_dir, PathBuf::from("/tmp/mem-state"));
        assert_eq!(cli.node_id, 1);
        assert_eq!(
            cli.raft_listen,
            "127.0.0.1:0".parse::<SocketAddr>().unwrap()
        );
        assert!(cli.peers.is_empty());
        assert!(cli.addr_file.is_none());
        assert!(cli.tls.is_none());
    }

    #[test]
    fn parse_full_tls_and_cluster_flags() {
        let ParseOutcome::Run(cli) = parse_args_from([
            "--listen",
            "127.0.0.1:7100",
            "--state-dir",
            "/var/lib/membership",
            "--node-id",
            "2",
            "--raft-listen",
            "127.0.0.1:7200",
            "--peer",
            "1=127.0.0.1:7201",
            "--peer",
            "3=127.0.0.1:7203",
            "--addr-file",
            "/run/mem.addr",
            "--tls-cert",
            "/etc/svid/cert.pem",
            "--tls-key",
            "/etc/svid/key.pem",
            "--tls-trust-bundle",
            "/etc/svid/bundle.pem",
            "--tls-trust-domain",
            "rvisor.internal",
            "--tls-region",
            "us-east-1",
        ])
        .unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(cli.node_id, 2);
        assert_eq!(cli.peers.len(), 2);
        assert_eq!(cli.addr_file.as_deref(), Some(Path::new("/run/mem.addr")));
        let tls = cli.tls.expect("expected TLS config");
        assert_eq!(tls.cert, PathBuf::from("/etc/svid/cert.pem"));
        assert_eq!(tls.key, PathBuf::from("/etc/svid/key.pem"));
        assert_eq!(tls.trust_bundle, PathBuf::from("/etc/svid/bundle.pem"));
        assert_eq!(tls.trust_domain, "rvisor.internal");
        assert_eq!(tls.region, "us-east-1");
    }

    #[test]
    fn reject_partial_tls_flags() {
        let err = parse_args_from([
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/s",
            "--tls-cert",
            "/tmp/cert.pem",
            "--tls-key",
            "/tmp/key.pem",
        ])
        .err()
        .expect("partial TLS flags must fail");
        assert!(err.contains("partial TLS flags"), "unexpected error: {err}");
    }

    #[test]
    fn reject_zero_node_id_and_bad_peers() {
        assert!(
            parse_args_from([
                "--listen",
                "127.0.0.1:0",
                "--state-dir",
                "/tmp/s",
                "--node-id",
                "0",
            ])
            .is_err()
        );
        assert!(
            parse_args_from([
                "--listen",
                "127.0.0.1:0",
                "--state-dir",
                "/tmp/s",
                "--peer",
                "not-a-peer",
            ])
            .is_err()
        );
        assert!(
            parse_args_from([
                "--listen",
                "127.0.0.1:0",
                "--state-dir",
                "/tmp/s",
                "--peer",
                "2=127.0.0.1:7001",
                "--peer",
                "2=127.0.0.1:7002",
            ])
            .is_err()
        );
    }

    #[test]
    fn help_flag_returns_help() {
        assert!(matches!(
            parse_args_from(["--help"]),
            Ok(ParseOutcome::Help)
        ));
    }
}
