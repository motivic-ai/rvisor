#![forbid(unsafe_code)]

//! `rvisor-infra-scheduler` v0 binary.
//!
//! Usage:
//! ```text
//! rvisor-infra-scheduler --listen <host:port>
//!                        [--state-dir <dir>]
//!                        [--log <host:port>]
//!                        [--addr-file <path>]
//!                        [--lease-duration-ms <ms>]
//!                        [--fence-margin-ms <ms>]
//!                        [--shard-id <u16>]
//!                        [--leader-term <u64>]
//!                        [--batch-room-shards <u16>]
//!                        [--membership-addr <host:port>]
//!                        [--tunnel-key-file <path>]
//!                        [--tls-cert <pem> --tls-key <pem> --tls-trust-bundle <pem>
//!                         --tls-trust-domain <domain> --tls-region <region>
//!                         [--tls-log-shard <name>]]
//! ```

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
#[cfg(unix)]
use std::time::Duration;

use rvisor_infra_log::{LogMtlsConnector, SyncMode};
use rvisor_infra_membership::MembershipMtlsConnector;
use rvisor_infra_scheduler::{
    DEFAULT_FENCE_MARGIN_MS, DEFAULT_LEASE_DURATION_MS, DEFAULT_MAX_CONNECTIONS,
    DEFAULT_TELEMETRY_INTERVAL_MS, LogMode, SchedulerConfig, SchedulerMtlsConfig, SchedulerServer,
};
use rvisor_infra_svid::{
    PemSvidReloader, SvidId, SvidPemPaths, SvidRole, SvidRoleKind, load_svid_from_pem_files,
};
use rvisor_protocol::{LeaderTerm, ShardId};

#[cfg(unix)]
const PERIODIC_SVID_RELOAD_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Eq, PartialEq)]
struct TlsCliArgs {
    cert_path: PathBuf,
    key_path: PathBuf,
    trust_bundle_path: PathBuf,
    trust_domain: String,
    region: String,
    log_shard: String,
}

#[derive(Debug, Eq, PartialEq)]
struct CliArgs {
    listen: String,
    state_dir: Option<PathBuf>,
    log_addr: Option<String>,
    addr_file: Option<PathBuf>,
    lease_duration_ms: u64,
    fence_margin_ms: u64,
    shard_id: ShardId,
    leader_term: LeaderTerm,
    batch_room_shards: u16,
    membership_addrs: Vec<SocketAddr>,
    tunnel_key_file: Option<PathBuf>,
    tls: Option<TlsCliArgs>,
}

fn usage() -> &'static str {
    "Usage: rvisor-infra-scheduler --listen <host:port> [--state-dir <dir>] [--log <host:port>] \
     [--addr-file <path>] [--lease-duration-ms <ms>] [--fence-margin-ms <ms>] \
     [--shard-id <u16>] [--leader-term <u64>] [--batch-room-shards <u16>] \
     [--membership-addr <host:port>] [--tunnel-key-file <path>] \
     [--tls-cert <pem> --tls-key <pem> --tls-trust-bundle <pem> \
     --tls-trust-domain <domain> --tls-region <region> [--tls-log-shard <name>]]\n\
     \x20 --tunnel-key-file <path>  Cluster dataplane tunnel key as 64 hex chars (optional trailing newline); omit to draw a random key at startup. A fleet with more than one scheduler process must pass the same file to each."
}

fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_tunnel_key_hex(raw: &[u8]) -> Result<[u8; 32], &'static str> {
    let hex = raw.strip_suffix(b"\n").unwrap_or(raw);
    if hex.len() != 64 {
        return Err(
            "must hold exactly 64 hexadecimal characters (optionally followed by one newline)",
        );
    }
    let mut key = [0u8; 32];
    let (pairs, _) = hex.as_chunks::<2>();
    for (slot, pair) in key.iter_mut().zip(pairs) {
        let hi = decode_hex_nibble(pair[0])
            .ok_or("must contain only hexadecimal characters (0-9, a-f, A-F)")?;
        let lo = decode_hex_nibble(pair[1])
            .ok_or("must contain only hexadecimal characters (0-9, a-f, A-F)")?;
        *slot = (hi << 4) | lo;
    }
    if key == [0u8; 32] {
        return Err("must not be all zeros");
    }
    Ok(key)
}

/// Read the cluster tunnel key from `--tunnel-key-file`: 64 hex chars with an optional single
/// trailing newline, rejecting all-zero keys. Errors name the flag and path, never the contents.
fn read_tunnel_key_file(path: &Path) -> Result<[u8; 32], String> {
    let file = fs::File::open(path)
        .map_err(|e| format!("cannot read --tunnel-key-file `{}`: {e}", path.display()))?;
    let mut raw = Vec::with_capacity(66);
    file.take(66)
        .read_to_end(&mut raw)
        .map_err(|e| format!("cannot read --tunnel-key-file `{}`: {e}", path.display()))?;
    parse_tunnel_key_hex(&raw)
        .map_err(|reason| format!("invalid --tunnel-key-file `{}`: {reason}", path.display()))
}

fn resolve_membership_addr(raw: &str) -> Result<SocketAddr, String> {
    if let Ok(addr) = raw.parse::<SocketAddr>() {
        return Ok(addr);
    }
    raw.to_socket_addrs()
        .map_err(|e| format!("invalid --membership-addr '{raw}': {e}"))?
        .next()
        .ok_or_else(|| format!("invalid --membership-addr '{raw}': resolved to no addresses"))
}

fn parse_membership_addrs(raw_list: &str, out: &mut Vec<SocketAddr>) -> Result<(), String> {
    let mut added = 0usize;
    for part in raw_list.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            return Err(format!(
                "invalid --membership-addr '{raw_list}': empty address segment"
            ));
        }
        out.push(resolve_membership_addr(trimmed)?);
        added += 1;
    }
    if added == 0 {
        return Err("invalid --membership-addr: value must not be empty".to_string());
    }
    Ok(())
}

fn parse_args() -> Result<CliArgs, String> {
    let raw: Vec<String> = env::args().skip(1).collect();
    match parse_args_from(&raw)? {
        Some(cli) => Ok(cli),
        None => {
            println!("{}", usage());
            process::exit(0);
        }
    }
}

fn parse_args_from(raw_args: &[String]) -> Result<Option<CliArgs>, String> {
    let mut args = raw_args.iter();
    let mut listen: Option<String> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut log_addr: Option<String> = None;
    let mut addr_file: Option<PathBuf> = None;
    let mut lease_duration_ms = DEFAULT_LEASE_DURATION_MS;
    let mut fence_margin_ms = DEFAULT_FENCE_MARGIN_MS;
    let mut shard_id: ShardId = 0;
    let mut leader_term = LeaderTerm(1);
    let mut batch_room_shards: u16 = 1;
    let mut membership_addrs: Vec<SocketAddr> = Vec::new();
    let mut tunnel_key_file: Option<PathBuf> = None;

    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut tls_trust_bundle: Option<PathBuf> = None;
    let mut tls_trust_domain: Option<String> = None;
    let mut tls_region: Option<String> = None;
    let mut tls_log_shard: Option<String> = None;

    while let Some(arg) = args.next() {
        let (flag, inline_val) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (arg.as_str(), None),
        };
        let mut next_val = |flag_name: &str, hint: &str| -> Result<String, String> {
            if let Some(v) = inline_val {
                Ok(v.to_string())
            } else {
                args.next()
                    .cloned()
                    .ok_or_else(|| format!("{flag_name} requires a {hint} value"))
            }
        };

        match flag {
            "-h" | "--help" => {
                return Ok(None);
            }
            "--listen" => {
                listen = Some(next_val("--listen", "<host:port>")?);
            }
            "--state-dir" => {
                state_dir = Some(PathBuf::from(next_val("--state-dir", "<dir>")?));
            }
            "--log" => {
                log_addr = Some(next_val("--log", "<host:port>")?);
            }
            "--addr-file" => {
                addr_file = Some(PathBuf::from(next_val("--addr-file", "<path>")?));
            }
            "--lease-duration-ms" => {
                let raw = next_val("--lease-duration-ms", "<ms>")?;
                lease_duration_ms = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --lease-duration-ms '{raw}': {e}"))?;
            }
            "--fence-margin-ms" => {
                let raw = next_val("--fence-margin-ms", "<ms>")?;
                fence_margin_ms = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --fence-margin-ms '{raw}': {e}"))?;
            }
            "--shard-id" => {
                let raw = next_val("--shard-id", "<u16>")?;
                shard_id = raw
                    .parse::<ShardId>()
                    .map_err(|e| format!("invalid --shard-id '{raw}': {e}"))?;
            }
            "--leader-term" => {
                let raw = next_val("--leader-term", "<u64>")?;
                let term = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --leader-term '{raw}': {e}"))?;
                leader_term = LeaderTerm(term);
            }
            "--batch-room-shards" => {
                let raw = next_val("--batch-room-shards", "<u16>")?;
                batch_room_shards =
                    raw.parse::<u16>().ok().filter(|&n| n > 0).ok_or_else(|| {
                        format!("invalid --batch-room-shards '{raw}': want 1..=65535")
                    })?;
            }
            "--membership-addr" => {
                let raw = next_val("--membership-addr", "<host:port>")?;
                parse_membership_addrs(&raw, &mut membership_addrs)?;
            }
            "--tunnel-key-file" => {
                tunnel_key_file = Some(PathBuf::from(next_val("--tunnel-key-file", "<path>")?));
            }
            "--tls-cert" => {
                tls_cert = Some(PathBuf::from(next_val("--tls-cert", "<pem>")?));
            }
            "--tls-key" => {
                tls_key = Some(PathBuf::from(next_val("--tls-key", "<pem>")?));
            }
            "--tls-trust-bundle" => {
                tls_trust_bundle = Some(PathBuf::from(next_val("--tls-trust-bundle", "<pem>")?));
            }
            "--tls-trust-domain" => {
                tls_trust_domain = Some(next_val("--tls-trust-domain", "<domain>")?);
            }
            "--tls-region" => {
                tls_region = Some(next_val("--tls-region", "<region>")?);
            }
            "--tls-log-shard" => {
                let val = next_val("--tls-log-shard", "<name>")?;
                if val.is_empty() {
                    return Err("--tls-log-shard must be non-empty".to_string());
                }
                tls_log_shard = Some(val);
            }
            other => {
                return Err(format!("unknown argument: '{other}'\n{}", usage()));
            }
        }
    }

    let listen = listen.ok_or_else(|| format!("missing required --listen\n{}", usage()))?;
    if log_addr.is_none() && state_dir.is_none() {
        return Err(format!(
            "either --state-dir (embedded log) or --log (remote log) is required\n{}",
            usage()
        ));
    }
    if lease_duration_ms == 0 {
        return Err("--lease-duration-ms must be > 0".to_string());
    }
    if fence_margin_ms >= lease_duration_ms {
        return Err(format!(
            "--fence-margin-ms ({fence_margin_ms}) must be strictly less than --lease-duration-ms ({lease_duration_ms})"
        ));
    }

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
        if cert_path.as_os_str().is_empty()
            || key_path.as_os_str().is_empty()
            || trust_bundle_path.as_os_str().is_empty()
            || trust_domain.is_empty()
            || region.is_empty()
        {
            return Err("all --tls-* flag values must be non-empty".to_string());
        }
        let log_shard = tls_log_shard.unwrap_or_else(|| format!("shard-{shard_id}"));
        Some(TlsCliArgs {
            cert_path,
            key_path,
            trust_bundle_path,
            trust_domain,
            region,
            log_shard,
        })
    } else if tls_log_shard.is_some() {
        return Err(
            "--tls-log-shard requires --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, and --tls-region"
                .to_string(),
        );
    } else {
        None
    };

    Ok(Some(CliArgs {
        listen,
        state_dir,
        log_addr,
        addr_file,
        lease_duration_ms,
        fence_margin_ms,
        shard_id,
        leader_term,
        batch_room_shards,
        membership_addrs,
        tunnel_key_file,
        tls,
    }))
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

fn validate_scheduler_leaf_identity(svid_id: &SvidId, expected_region: &str) -> Result<(), String> {
    match svid_id.role() {
        Ok(SvidRole::Scheduler { region, .. }) => {
            if region != expected_region {
                return Err(format!(
                    "loaded leaf SVID {svid_id} has region {region:?}, expected {expected_region:?}"
                ));
            }
            Ok(())
        }
        Ok(other) => Err(format!(
            "loaded leaf SVID {svid_id} has role {:?}, expected {:?}",
            other.kind(),
            SvidRoleKind::Scheduler
        )),
        Err(err) => Err(format!(
            "loaded leaf SVID {svid_id} has invalid SPIFFE role: {err}"
        )),
    }
}

struct LoadedSchedulerMtls {
    listener_config: SchedulerMtlsConfig,
    log_connector: Option<LogMtlsConnector>,
    membership_connector: Option<MembershipMtlsConnector>,
    reloader: PemSvidReloader,
}

fn load_and_build_mtls(
    tls: &TlsCliArgs,
    has_remote_log: bool,
    has_membership: bool,
) -> Result<LoadedSchedulerMtls, String> {
    let paths = SvidPemPaths::new(
        &tls.cert_path,
        &tls.key_path,
        &tls.trust_bundle_path,
        &tls.trust_domain,
    );
    let loaded = load_svid_from_pem_files(&paths)
        .map_err(|e| format!("failed to load mTLS SVID PEM files: {e}"))?;

    validate_scheduler_leaf_identity(&loaded.svid_id, &tls.region)?;

    let expected_region = tls.region.clone();
    let reloader = PemSvidReloader::from_loaded(paths, &loaded)
        .with_expected_role(SvidRoleKind::Scheduler)
        .with_validator(move |leaf, _bundle| {
            validate_scheduler_leaf_identity(&leaf.svid_id, &expected_region)
        });

    let listener_config = SchedulerMtlsConfig::new(
        &tls.trust_domain,
        &tls.region,
        Arc::clone(reloader.resolver()),
        reloader.trust_bundle().clone(),
    );

    let log_connector = if has_remote_log {
        Some(
            LogMtlsConnector::from_rotating_stores(
                &tls.trust_domain,
                &tls.region,
                Some(tls.log_shard.clone()),
                Arc::clone(reloader.resolver()),
                reloader.trust_bundle().clone(),
            )
            .map_err(|e| format!("failed to build remote log mTLS connector: {e}"))?,
        )
    } else {
        None
    };

    let membership_connector = if has_membership {
        Some(
            MembershipMtlsConnector::from_rotating_stores(
                &tls.trust_domain,
                &tls.region,
                Arc::clone(reloader.resolver()),
                reloader.trust_bundle().clone(),
            )
            .map_err(|e| format!("failed to build membership mTLS connector: {e}"))?,
        )
    } else {
        None
    };

    Ok(LoadedSchedulerMtls {
        listener_config,
        log_connector,
        membership_connector,
        reloader,
    })
}

#[cfg(unix)]
fn install_shutdown_signal_handlers(stop: &Arc<AtomicBool>) -> io::Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM};

    for sig in [SIGINT, SIGTERM] {
        signal_hook::flag::register_conditional_shutdown(sig, 1, Arc::clone(stop))
            .and_then(|_| signal_hook::flag::register(sig, Arc::clone(stop)))?;
    }
    Ok(())
}

fn run() -> Result<(), String> {
    let cli = parse_args()?;
    let tunnel_key = cli
        .tunnel_key_file
        .as_deref()
        .map(read_tunnel_key_file)
        .transpose()?;

    #[cfg(unix)]
    let mut _svid_reload_handle: Option<rvisor_infra_svid::PemSvidReloadHandle> = None;

    let (mtls_config, log_mtls, membership_mtls) = if let Some(ref tls) = cli.tls {
        let loaded = load_and_build_mtls(
            tls,
            cli.log_addr.is_some(),
            !cli.membership_addrs.is_empty(),
        )?;
        #[cfg(unix)]
        {
            let handle = rvisor_infra_svid::spawn_pem_reloader(
                loaded.reloader,
                Some(PERIODIC_SVID_RELOAD_INTERVAL),
                |trigger, res| match res {
                    Ok(rvisor_infra_svid::PemReloadOutcome::Swapped(svid_id)) => {
                        eprintln!("rvisor-infra-scheduler: {trigger:?} reloaded SVID {svid_id}");
                    }
                    Ok(rvisor_infra_svid::PemReloadOutcome::Unchanged) => {}
                    Err(err) => {
                        eprintln!("rvisor-infra-scheduler: {trigger:?} SVID reload failed: {err}");
                    }
                },
            )
            .map_err(|e| format!("failed to register SIGHUP SVID reloader: {e}"))?;
            _svid_reload_handle = Some(handle);
        }
        #[cfg(not(unix))]
        let _ = loaded.reloader;

        (
            Some(loaded.listener_config),
            loaded.log_connector,
            loaded.membership_connector,
        )
    } else {
        (None, None, None)
    };

    let log_mode = if let Some(addr) = cli.log_addr {
        LogMode::Remote { addr }
    } else {
        LogMode::Embedded {
            state_dir: cli.state_dir.expect("validated above"),
            shard_id: cli.shard_id,
            leader_term: cli.leader_term,
            sync_mode: SyncMode::Always,
        }
    };

    let mut cfg = SchedulerConfig::embedded_in_memory(cli.listen);
    cfg.log_mode = log_mode;
    cfg.lease_duration_ms = cli.lease_duration_ms;
    cfg.fence_margin_ms = cli.fence_margin_ms;
    cfg.telemetry_interval_ms = DEFAULT_TELEMETRY_INTERVAL_MS;
    cfg.max_connections = DEFAULT_MAX_CONNECTIONS;
    cfg.batch_room_shards = cli.batch_room_shards;
    cfg.membership_addrs = cli.membership_addrs;
    cfg.tunnel_key = tunnel_key;
    cfg.mtls = mtls_config;
    cfg.log_mtls = log_mtls;
    cfg.membership_mtls = membership_mtls;

    let mut server =
        SchedulerServer::start(cfg).map_err(|e| format!("failed to start scheduler: {e}"))?;
    let bound = server.local_addr();

    if let Some(addr_file) = &cli.addr_file {
        write_addr_file_atomic(addr_file, &bound.to_string())
            .map_err(|e| format!("failed to write addr file {}: {e}", addr_file.display()))?;
    }

    #[cfg(unix)]
    let stop = {
        let stop = Arc::new(AtomicBool::new(false));
        install_shutdown_signal_handlers(&stop)
            .map_err(|e| format!("failed to install SIGINT/SIGTERM handlers: {e}"))?;
        stop
    };

    println!("listening={bound}");
    let _ = io::stdout().flush();

    #[cfg(unix)]
    {
        while !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(50));
        }
        server.shutdown();
        drop(_svid_reload_handle);
        Ok(())
    }
    #[cfg(not(unix))]
    {
        // Keep server alive until terminated by signal/parent process.
        let _keep_alive = server;
        loop {
            thread::park();
        }
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("rvisor-infra-scheduler: {err}");
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_repeatable_membership_addr_flag() {
        let args: Vec<String> = vec![
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/unused",
            "--membership-addr",
            "127.0.0.1:7001",
            "--membership-addr=127.0.0.1:7002,127.0.0.1:7003",
        ]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();

        let parsed = parse_args_from(&args).expect("parse").expect("not help");
        assert_eq!(
            parsed.membership_addrs,
            vec![
                "127.0.0.1:7001".parse::<SocketAddr>().unwrap(),
                "127.0.0.1:7002".parse::<SocketAddr>().unwrap(),
                "127.0.0.1:7003".parse::<SocketAddr>().unwrap(),
            ]
        );

        for bad in ["", "   ", ",,,", "127.0.0.1:7001,", ",127.0.0.1:7001"] {
            let bad_args: Vec<String> = vec![
                "--listen".to_owned(),
                "127.0.0.1:0".to_owned(),
                "--state-dir".to_owned(),
                "/tmp/unused".to_owned(),
                "--membership-addr".to_owned(),
                bad.to_owned(),
            ];
            assert!(
                parse_args_from(&bad_args).is_err(),
                "expected parse error for --membership-addr '{bad}'"
            );
        }
    }

    #[test]
    fn parses_tunnel_key_file_flag_and_usage_documents_multi_scheduler() {
        let args: Vec<String> = vec![
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/unused",
            "--tunnel-key-file",
            "/etc/rvisor/tunnel.key",
        ]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
        let parsed = parse_args_from(&args).expect("parse").expect("not help");
        assert_eq!(
            parsed.tunnel_key_file,
            Some(PathBuf::from("/etc/rvisor/tunnel.key"))
        );

        let inline_args: Vec<String> = vec![
            "--listen=127.0.0.1:0",
            "--state-dir=/tmp/unused",
            "--tunnel-key-file=/var/run/tunnel.key",
        ]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
        let parsed = parse_args_from(&inline_args)
            .expect("parse")
            .expect("not help");
        assert_eq!(
            parsed.tunnel_key_file,
            Some(PathBuf::from("/var/run/tunnel.key"))
        );

        let missing_val: Vec<String> = vec![
            "--listen".to_owned(),
            "127.0.0.1:0".to_owned(),
            "--state-dir".to_owned(),
            "/tmp/unused".to_owned(),
            "--tunnel-key-file".to_owned(),
        ];
        let err = parse_args_from(&missing_val).expect_err("missing value");
        assert!(err.contains("--tunnel-key-file"), "{err}");

        assert!(usage().contains("--tunnel-key-file"));
        assert!(usage().contains("more than one scheduler process"));
        assert!(usage().contains("--tls-cert"));
        assert!(usage().contains("--tls-log-shard"));
    }

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn parse_tls_args_defaults_log_shard_from_shard_id() {
        let parsed = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--log",
            "127.0.0.1:9000",
            "--shard-id",
            "3",
            "--tls-cert",
            "/etc/rvisor/sched.crt",
            "--tls-key",
            "/etc/rvisor/sched.key",
            "--tls-trust-bundle",
            "/etc/rvisor/bundle.pem",
            "--tls-trust-domain",
            "rvisor.internal",
            "--tls-region",
            "us-west",
        ]))
        .expect("parse tls")
        .expect("not help");

        assert_eq!(
            parsed.tls,
            Some(TlsCliArgs {
                cert_path: PathBuf::from("/etc/rvisor/sched.crt"),
                key_path: PathBuf::from("/etc/rvisor/sched.key"),
                trust_bundle_path: PathBuf::from("/etc/rvisor/bundle.pem"),
                trust_domain: "rvisor.internal".into(),
                region: "us-west".into(),
                log_shard: "shard-3".into(),
            })
        );
    }

    #[test]
    fn parse_tls_args_with_explicit_log_shard() {
        let parsed = parse_args_from(&s(&[
            "--listen=127.0.0.1:0",
            "--log=127.0.0.1:9000",
            "--shard-id=3",
            "--tls-cert=/etc/rvisor/sched.crt",
            "--tls-key=/etc/rvisor/sched.key",
            "--tls-trust-bundle=/etc/rvisor/bundle.pem",
            "--tls-trust-domain=rvisor.internal",
            "--tls-region=us-west",
            "--tls-log-shard=custom-shard",
        ]))
        .expect("parse tls with explicit log shard")
        .expect("not help");

        assert_eq!(parsed.tls.expect("tls").log_shard, "custom-shard");
    }

    #[test]
    fn parse_rejects_every_partial_tls_flag_set() {
        let required = [
            ("--tls-cert", "/etc/rvisor/sched.crt"),
            ("--tls-key", "/etc/rvisor/sched.key"),
            ("--tls-trust-bundle", "/etc/rvisor/bundle.pem"),
            ("--tls-trust-domain", "rvisor.internal"),
            ("--tls-region", "us-west"),
        ];
        for omit_idx in 0..required.len() {
            let mut args = s(&["--listen", "127.0.0.1:0", "--state-dir", "/tmp/unused"]);
            for (idx, (flag, val)) in required.iter().enumerate() {
                if idx != omit_idx {
                    args.push((*flag).to_owned());
                    args.push((*val).to_owned());
                }
            }
            let err = parse_args_from(&args).expect_err("partial tls flags must fail closed");
            assert!(
                err.contains("partial TLS configuration"),
                "omit_idx={omit_idx} err={err}"
            );
            assert!(
                err.contains(required[omit_idx].0),
                "omit_idx={omit_idx} err={err}"
            );
        }
    }

    #[test]
    fn parse_rejects_tls_log_shard_without_tls_flags() {
        let err = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--log",
            "127.0.0.1:9000",
            "--tls-log-shard",
            "shard-0",
        ]))
        .expect_err("--tls-log-shard without --tls-* must fail closed");
        assert!(err.contains("--tls-log-shard requires"), "err={err}");
    }

    #[test]
    fn parse_rejects_empty_tls_values() {
        let empty_region = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--log",
            "127.0.0.1:9000",
            "--tls-cert",
            "/etc/rvisor/sched.crt",
            "--tls-key",
            "/etc/rvisor/sched.key",
            "--tls-trust-bundle",
            "/etc/rvisor/bundle.pem",
            "--tls-trust-domain",
            "rvisor.internal",
            "--tls-region",
            "",
        ]))
        .expect_err("empty --tls-region must fail");
        assert!(empty_region.contains("non-empty"), "err={empty_region}");

        let empty_shard = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--log",
            "127.0.0.1:9000",
            "--tls-cert",
            "/etc/rvisor/sched.crt",
            "--tls-key",
            "/etc/rvisor/sched.key",
            "--tls-trust-bundle",
            "/etc/rvisor/bundle.pem",
            "--tls-trust-domain",
            "rvisor.internal",
            "--tls-region",
            "us-west",
            "--tls-log-shard",
            "",
        ]))
        .expect_err("empty --tls-log-shard must fail");
        assert!(
            empty_shard.contains("--tls-log-shard must be non-empty"),
            "err={empty_shard}"
        );
    }

    #[test]
    fn validate_scheduler_leaf_identity_rejects_wrong_role_and_region() {
        let ok_id = SvidId::from_role(
            "rvisor.internal",
            &SvidRole::scheduler("us-west", "sched-1"),
        )
        .expect("valid scheduler SvidId");
        validate_scheduler_leaf_identity(&ok_id, "us-west").expect("matching role and region");

        let wrong_region_err = validate_scheduler_leaf_identity(&ok_id, "us-east")
            .expect_err("wrong region must fail");
        assert!(
            wrong_region_err.contains("region"),
            "err={wrong_region_err}"
        );

        let worker_id =
            SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "worker-1"))
                .expect("valid worker SvidId");
        let wrong_role_err = validate_scheduler_leaf_identity(&worker_id, "us-west")
            .expect_err("non-Scheduler role must fail");
        assert!(
            wrong_role_err.contains("expected Scheduler"),
            "err={wrong_role_err}"
        );
    }

    #[test]
    fn load_and_build_mtls_rejects_wrong_role_and_blocks_wrong_region_reload() {
        use rvisor_infra_svid::{
            DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS,
            TwoLoopAuthority, now_unix_secs, write_svid_pem_files,
        };
        use std::sync::atomic::{AtomicU64, Ordering};

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = env::temp_dir().join(format!(
            "rvisor-sched-main-mtls-{}-{}",
            process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());

        let now = now_unix_secs();
        let auth = TwoLoopAuthority::new(
            "rvisor.internal",
            now - 60,
            DEFAULT_ROOT_TTL_SECS,
            DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("bootstrap authority");
        let bundle = auth.trust_bundle_store().current();
        let paths = SvidPemPaths::new(
            dir.join("sched.crt"),
            dir.join("sched.key"),
            dir.join("bundle.pem"),
            "rvisor.internal",
        );

        let tls_args = TlsCliArgs {
            cert_path: paths.cert_chain.clone(),
            key_path: paths.private_key.clone(),
            trust_bundle_path: paths.trust_bundle.clone(),
            trust_domain: "rvisor.internal".into(),
            region: "us-west".into(),
            log_shard: "shard-0".into(),
        };

        // Non-scheduler leaf fails closed.
        let api_id = SvidId::from_role("rvisor.internal", &SvidRole::api("us-west", "api-1"))
            .expect("api id");
        let api_leaf = auth
            .issue_leaf(&api_id, now - 60, DEFAULT_LEAF_TTL_SECS)
            .expect("api leaf");
        write_svid_pem_files(&paths, &api_leaf, &bundle).expect("write api pems");
        let err = load_and_build_mtls(&tls_args, true, false)
            .err()
            .expect("api leaf must fail");
        assert!(err.contains("expected Scheduler"), "err={err}");

        // Valid scheduler leaf succeeds and builds reloader with region validator.
        let sched_id = SvidId::from_role(
            "rvisor.internal",
            &SvidRole::scheduler("us-west", "sched-1"),
        )
        .expect("sched id");
        let sched_leaf = auth
            .issue_leaf(&sched_id, now - 60, DEFAULT_LEAF_TTL_SECS)
            .expect("sched leaf");
        write_svid_pem_files(&paths, &sched_leaf, &bundle).expect("write sched pems");
        let loaded = load_and_build_mtls(&tls_args, true, true).expect("valid scheduler mtls");
        assert!(loaded.log_connector.is_some());
        assert!(loaded.membership_connector.is_some());

        // Overwriting PEMs with a wrong-region scheduler leaf must fail reload cleanly.
        let wrong_region_id = SvidId::from_role(
            "rvisor.internal",
            &SvidRole::scheduler("us-east", "sched-1"),
        )
        .expect("wrong region id");
        let wrong_region_leaf = auth
            .issue_leaf(&wrong_region_id, now - 60, DEFAULT_LEAF_TTL_SECS)
            .expect("wrong region leaf");
        write_svid_pem_files(&paths, &wrong_region_leaf, &bundle).expect("write wrong region pems");
        let reload_err = loaded
            .reloader
            .reload_now()
            .expect_err("wrong-region reload must fail closed");
        assert!(
            reload_err.to_string().contains("region"),
            "err={reload_err}"
        );
        assert_eq!(loaded.reloader.reloads_failed(), 1);
        assert_eq!(loaded.reloader.reloads_succeeded(), 0);
    }
}
