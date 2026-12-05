#![forbid(unsafe_code)]

//! `rvisor-infra-scheduler` daemon binary.
//!
//! Usage:
//! ```text
//! rvisor-infra-scheduler --listen <host:port>
//!                        [--state-dir <dir> | --log <host:port> | --durability memory]
//!                        [--durability <disk|memory>]
//!                        [--region <region>]
//!                        [--placement-policy <builtin|hook-chain>]
//!                        [--addr-file <path>]
//!                        [--lease-duration-ms <ms>]
//!                        [--fence-margin-ms <ms>]
//!                        [--shard-id <u16>]
//!                        [--leader-term <u64>]
//!                        [--batch-room-shards <u16>]
//!                        [--membership-addr <host:port>]
//!                        [--data-addr <host:port>]
//!                        [--tunnel-key-file <path>]
//!                        [--tls-cert <pem> --tls-key <pem> --tls-trust-bundle <pem>
//!                         --tls-trust-domain <domain> --tls-region <region>
//!                         [--tls-log-shard <name>]]
//! ```

use std::env;
use std::fs;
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

use rvisor_common::cli::{DurabilityMode, format_version};
use rvisor_common::fs::write_addr_file;
use rvisor_infra_data::DataClient;
use rvisor_infra_log::{LogMtlsConnector, SyncMode};
use rvisor_infra_membership::MembershipMtlsConnector;
use rvisor_infra_scheduler::{
    BuiltinPlacementFallback, DEFAULT_FENCE_MARGIN_MS, DEFAULT_LEASE_DURATION_MS,
    DEFAULT_MAX_CONNECTIONS, DEFAULT_TELEMETRY_INTERVAL_MS, DataClientQuotaBackend, HookChain,
    HookChainHandle, LogMode, PlacementHardGuardrail, QuotaBillingConfig, QuotaBillingEnforcer,
    SchedulerConfig, SchedulerMtlsConfig, SchedulerServer,
};
use rvisor_infra_svid::service::ServicePemBootstrap;
use rvisor_infra_svid::{
    PeerPolicy, PemSvidReloader, RotatingSvidStore, SvidId, SvidPemPaths, SvidRole, SvidRoleKind,
    TrustBundleStore, build_mtls_client_config,
};
use rvisor_protocol::{BINARY_VERSION_TAG, LeaderTerm, ShardId};

#[cfg(unix)]
const PERIODIC_SVID_RELOAD_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum PlacementPolicyMode {
    Builtin,
    HookChain,
}

impl PlacementPolicyMode {
    fn parse(raw: &str) -> Result<Self, String> {
        if raw.eq_ignore_ascii_case("builtin") {
            Ok(Self::Builtin)
        } else if raw.eq_ignore_ascii_case("hook-chain") {
            Ok(Self::HookChain)
        } else {
            Err(format!(
                "invalid --placement-policy '{raw}': expected 'builtin' or 'hook-chain'"
            ))
        }
    }
}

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
enum CliAction {
    Run(Box<CliArgs>),
    Help,
    Version,
}

#[derive(Debug, Eq, PartialEq)]
struct CliArgs {
    listen: String,
    state_dir: Option<PathBuf>,
    log_addr: Option<String>,
    durability: Option<DurabilityMode>,
    region: Option<String>,
    placement_policy: PlacementPolicyMode,
    addr_file: Option<PathBuf>,
    lease_duration_ms: u64,
    fence_margin_ms: u64,
    shard_id: ShardId,
    leader_term: LeaderTerm,
    batch_room_shards: u16,
    membership_addrs: Vec<SocketAddr>,
    data_addr: Option<String>,
    tunnel_key_file: Option<PathBuf>,
    tls: Option<TlsCliArgs>,
}

fn usage() -> &'static str {
    "Usage: rvisor-infra-scheduler --listen <host:port> [--state-dir <dir>] [--log <host:port>] \
     [--durability <disk|memory>] [--region <region>] [--placement-policy <builtin|hook-chain>] \
     [--addr-file <path>] [--lease-duration-ms <ms>] [--fence-margin-ms <ms>] \
     [--shard-id <u16>] [--leader-term <u64>] [--batch-room-shards <u16>] \
     [--membership-addr <host:port>] [--data-addr <host:port>] [--tunnel-key-file <path>] \
     [--tls-cert <pem> --tls-key <pem> --tls-trust-bundle <pem> \
     --tls-trust-domain <domain> --tls-region <region> [--tls-log-shard <name>]] \
     [-V | --version] [-h | --help]\n\
     \x20 --durability <disk|memory>  Explicit storage durability mode ('memory' opts into ephemeral in-memory log without --state-dir).\n\
     \x20 --data-addr <host:port>     rvisor-infra-data endpoint for live heartbeat DictDebit quota billing.\n\
     \x20 --tunnel-key-file <path>    Cluster dataplane tunnel key as 64 hex chars (optional trailing newline); omit to draw a random key at startup. A fleet with more than one scheduler process must pass the same file to each."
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
        CliAction::Run(cli) => Ok(*cli),
        CliAction::Help => {
            println!("{}", usage());
            process::exit(0);
        }
        CliAction::Version => {
            println!(
                "{}",
                format_version("rvisor-infra-scheduler", BINARY_VERSION_TAG)
            );
            process::exit(0);
        }
    }
}

fn parse_args_from(raw_args: &[String]) -> Result<CliAction, String> {
    let mut args = raw_args.iter();
    let mut listen: Option<String> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut log_addr: Option<String> = None;
    let mut durability: Option<DurabilityMode> = None;
    let mut region: Option<String> = None;
    let mut placement_policy = PlacementPolicyMode::Builtin;
    let mut addr_file: Option<PathBuf> = None;
    let mut lease_duration_ms = DEFAULT_LEASE_DURATION_MS;
    let mut fence_margin_ms = DEFAULT_FENCE_MARGIN_MS;
    let mut shard_id: ShardId = 0;
    let mut leader_term = LeaderTerm(1);
    let mut batch_room_shards: u16 = 1;
    let mut membership_addrs: Vec<SocketAddr> = Vec::new();
    let mut data_addr: Option<String> = None;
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
                return Ok(CliAction::Help);
            }
            "-V" | "--version" => {
                return Ok(CliAction::Version);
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
            "--durability" => {
                let raw = next_val("--durability", "<disk|memory>")?;
                durability = Some(DurabilityMode::parse(&raw).map_err(|e| e.to_string())?);
            }
            "--region" => {
                let val = next_val("--region", "<region>")?;
                if val.is_empty() {
                    return Err("--region must be non-empty".to_string());
                }
                region = Some(val);
            }
            "--placement-policy" => {
                let raw = next_val("--placement-policy", "<builtin|hook-chain>")?;
                placement_policy = PlacementPolicyMode::parse(&raw)?;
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
            "--data-addr" => {
                let val = next_val("--data-addr", "<host:port>")?;
                if val.trim().is_empty() {
                    return Err("--data-addr must be non-empty".to_string());
                }
                data_addr = Some(val);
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
    match durability {
        Some(DurabilityMode::Memory) => {
            if log_addr.is_some() || state_dir.is_some() {
                return Err(
                    "--durability memory cannot be combined with --state-dir or --log".to_string(),
                );
            }
        }
        Some(DurabilityMode::Disk) => {
            if log_addr.is_none() && state_dir.is_none() {
                return Err(format!(
                    "--durability disk requires --state-dir (embedded log) or --log (remote log)\n{}",
                    usage()
                ));
            }
        }
        None => {
            if log_addr.is_none() && state_dir.is_none() {
                return Err(format!(
                    "either --state-dir (embedded log), --log (remote log), or --durability memory is required\n{}",
                    usage()
                ));
            }
        }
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
        let tls_reg = tls_region.ok_or_else(|| {
            "partial TLS configuration: missing --tls-region (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_string()
        })?;
        if cert_path.as_os_str().is_empty()
            || key_path.as_os_str().is_empty()
            || trust_bundle_path.as_os_str().is_empty()
            || trust_domain.is_empty()
            || tls_reg.is_empty()
        {
            return Err("all --tls-* flag values must be non-empty".to_string());
        }
        if let Some(ref cli_reg) = region
            && cli_reg != &tls_reg
        {
            return Err(format!(
                "--region '{cli_reg}' conflicts with --tls-region '{tls_reg}'"
            ));
        }
        let log_shard = tls_log_shard.unwrap_or_else(|| format!("shard-{shard_id}"));
        Some(TlsCliArgs {
            cert_path,
            key_path,
            trust_bundle_path,
            trust_domain,
            region: tls_reg,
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

    let effective_region = region.or_else(|| tls.as_ref().map(|t| t.region.clone()));

    Ok(CliAction::Run(Box::new(CliArgs {
        listen,
        state_dir,
        log_addr,
        durability,
        region: effective_region,
        placement_policy,
        addr_file,
        lease_duration_ms,
        fence_margin_ms,
        shard_id,
        leader_term,
        batch_room_shards,
        membership_addrs,
        data_addr,
        tunnel_key_file,
        tls,
    })))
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

struct DataMtlsCredentials {
    trust_domain: String,
    region: String,
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
}

struct LoadedSchedulerMtls {
    listener_config: SchedulerMtlsConfig,
    log_connector: Option<LogMtlsConnector>,
    membership_connector: Option<MembershipMtlsConnector>,
    data_credentials: Option<DataMtlsCredentials>,
    reloader: PemSvidReloader,
}

fn load_and_build_mtls(
    tls: &TlsCliArgs,
    has_remote_log: bool,
    has_membership: bool,
    has_data_addr: bool,
) -> Result<LoadedSchedulerMtls, String> {
    let paths = SvidPemPaths::new(
        &tls.cert_path,
        &tls.key_path,
        &tls.trust_bundle_path,
        &tls.trust_domain,
    );
    let loaded = ServicePemBootstrap::load_from_paths(paths, &tls.trust_domain, &tls.region)
        .map_err(|e| format!("failed to load mTLS SVID PEM files: {e}"))?;

    validate_scheduler_leaf_identity(&loaded.local_svid, &tls.region)?;

    let expected_region = tls.region.clone();
    let reloader = loaded
        .reloader()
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

    let data_credentials = if has_data_addr {
        Some(DataMtlsCredentials {
            trust_domain: tls.trust_domain.clone(),
            region: tls.region.clone(),
            resolver: Arc::clone(reloader.resolver()),
            trust_bundle: reloader.trust_bundle().clone(),
        })
    } else {
        None
    };

    Ok(LoadedSchedulerMtls {
        listener_config,
        log_connector,
        membership_connector,
        data_credentials,
        reloader,
    })
}

fn connect_billing_data_client(
    addr: &str,
    mtls: Option<&DataMtlsCredentials>,
) -> Result<DataClient, String> {
    if let Some(creds) = mtls {
        let sa = addr
            .to_socket_addrs()
            .map_err(|e| format!("invalid --data-addr '{addr}': {e}"))?
            .next()
            .ok_or_else(|| format!("invalid --data-addr '{addr}': resolved to no addresses"))?;
        let policy =
            PeerPolicy::roles_in_region(&creds.trust_domain, &creds.region, [SvidRoleKind::Log]);
        let client_cfg = build_mtls_client_config(
            Arc::clone(&creds.resolver),
            creds.trust_bundle.clone(),
            policy,
        )
        .map_err(|e| format!("failed to build data mTLS client config: {e}"))?;
        DataClient::connect_tcp_tls_default_name(sa, client_cfg)
            .map_err(|e| format!("failed to connect to --data-addr '{addr}' over mTLS: {e}"))
    } else {
        DataClient::connect_str(addr)
            .map_err(|e| format!("failed to connect to --data-addr '{addr}': {e}"))
    }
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

    let (mtls_config, log_mtls, membership_mtls, data_mtls) = if let Some(ref tls) = cli.tls {
        let loaded = load_and_build_mtls(
            tls,
            cli.log_addr.is_some(),
            !cli.membership_addrs.is_empty(),
            cli.data_addr.is_some(),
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
            loaded.data_credentials,
        )
    } else {
        (None, None, None, None)
    };

    let log_mode = if let Some(addr) = cli.log_addr {
        LogMode::Remote { addr }
    } else if cli.durability == Some(DurabilityMode::Memory) {
        LogMode::EmbeddedInMemory {
            shard_id: cli.shard_id,
            leader_term: cli.leader_term,
        }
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
    cfg.region = cli.region;
    cfg.tunnel_key = tunnel_key;
    cfg.mtls = mtls_config;
    cfg.log_mtls = log_mtls;
    cfg.membership_mtls = membership_mtls;
    if let Some(ref data_addr) = cli.data_addr {
        let client = connect_billing_data_client(data_addr, data_mtls.as_ref())?;
        let backend = DataClientQuotaBackend::open_or_create_default(client)
            .map_err(|e| format!("failed to open billing quota dict on '{data_addr}': {e}"))?;
        let enforcer = Arc::new(QuotaBillingEnforcer::new(
            Arc::new(backend),
            QuotaBillingConfig::default(),
        ));
        cfg = cfg.with_billing(enforcer);
    }
    if cli.placement_policy == PlacementPolicyMode::HookChain {
        let chain = HookChain::new(
            Vec::new(),
            Arc::new(BuiltinPlacementFallback::default()),
            Arc::new(PlacementHardGuardrail),
        );
        cfg.placement_hook_chain = Some(HookChainHandle::new(chain));
    }

    let mut server =
        SchedulerServer::start(cfg).map_err(|e| format!("failed to start scheduler: {e}"))?;
    let bound = server.local_addr();

    if let Some(addr_file) = &cli.addr_file {
        if let Some(parent) = addr_file.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create addr file parent {}: {e}",
                    parent.display()
                )
            })?;
        }
        write_addr_file(addr_file, bound)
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
#[path = "main_test.rs"]
mod tests;
