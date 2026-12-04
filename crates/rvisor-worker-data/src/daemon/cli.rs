//! CLI argument parsing and standalone entry point for `rvisor-worker-data`.

use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_common::cli::format_version;
use rvisor_common::cli::lexopt::{Arg, Parser, ValueExt};
use rvisor_infra_svid::pem::SvidPemPaths;
use rvisor_infra_svid::service::ServicePemBootstrap;
use rvisor_protocol::BINARY_VERSION_TAG;
use rvisor_ring::{RingConfig, RingPairConfig, SpinPolicy};

use crate::error::WorkerDataError;
use crate::mtls::{
    DEFAULT_DATA_SVID_SHARD, DEFAULT_DATA_TLS_SERVER_NAME, DEFAULT_SVID_RELOAD_INTERVAL_MS,
    build_data_upstream_client_tls, map_service_mtls_error, parse_server_name, spawn_tls_reloader,
};
use crate::proto::{
    DEFAULT_DATA_MAX_MSG_LEN, DEFAULT_DATA_RING_CAPACITY, DEFAULT_DATA_SPIN_BUDGET,
    DEFAULT_DATA_SPIN_ITERS,
};
use crate::upstream::{SocketDataUpstreamRelay, UpstreamEndpoint, parse_endpoint_list};

use super::{WorkerDataConfig, WorkerDataDaemon};

/// Validated mTLS 1.3 CLI configuration for upstream `rvisor-infra-data` connections.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataRelayTlsCliConfig {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    pub trust_bundle_path: PathBuf,
    pub trust_domain: String,
    pub region: String,
    pub shard: String,
    pub server_name: String,
    pub reload_interval_ms: u64,
}

/// Validated CLI arguments for [`run_data_relay_main`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataRelayCliArgs {
    pub listen_path: PathBuf,
    pub ring_capacity: u32,
    pub max_msg_len: u32,
    pub spin_iters: u32,
    pub spin_policy: SpinPolicy,
    pub default_ring_capacity: u32,
    pub default_queue_capacity: u32,
    pub visibility_timeout_ms: u64,
    pub exit_after_ms: Option<u64>,
    pub data_endpoints: Vec<UpstreamEndpoint>,
    pub tls: Option<DataRelayTlsCliConfig>,
}

/// Result of parsing `rvisor-worker-data` CLI arguments via [`parse_cli_args`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CliParseOutcome {
    Help,
    Version,
    Run(Box<DataRelayCliArgs>),
}

/// Parses and fail-closed validates CLI arguments for `rvisor-worker-data`.
///
/// Supports both `--flag value` and `--flag=value` forms.
pub fn parse_cli_args(args: &[String]) -> Result<CliParseOutcome, WorkerDataError> {
    let mut listen_path: Option<PathBuf> = None;
    let mut ring_capacity: u32 = DEFAULT_DATA_RING_CAPACITY;
    let mut max_msg_len: u32 = DEFAULT_DATA_MAX_MSG_LEN;
    let mut spin_iters: u32 = DEFAULT_DATA_SPIN_ITERS;
    let mut spin_policy: SpinPolicy = SpinPolicy::Duration(DEFAULT_DATA_SPIN_BUDGET);
    let mut default_ring_capacity: u32 = 65_536;
    let mut default_queue_capacity: u32 = 65_536;
    let mut visibility_timeout_ms: u64 = 30_000;
    let mut exit_after_ms: Option<u64> = None;
    let mut data_addr_specs: Vec<String> = Vec::new();

    let mut tls_cert: Option<String> = None;
    let mut tls_key: Option<String> = None;
    let mut tls_trust_bundle: Option<String> = None;
    let mut tls_trust_domain: Option<String> = None;
    let mut tls_region: Option<String> = None;
    let mut tls_shard: Option<String> = None;
    let mut tls_server_name: Option<String> = None;
    let mut tls_reload_interval_ms: Option<u64> = None;

    let mut parser = Parser::from_iter(
        std::iter::once("rvisor-worker-data").chain(args.iter().map(String::as_str)),
    );
    while let Some(arg) = parser
        .next()
        .map_err(|e| WorkerDataError::InvalidConfig(format!("invalid CLI argument: {e}")))?
    {
        match arg {
            Arg::Short('h') | Arg::Long("help") => return Ok(CliParseOutcome::Help),
            Arg::Short('V') | Arg::Long("version") => return Ok(CliParseOutcome::Version),
            Arg::Long("listen") => {
                let raw = take_flag_value(&mut parser, "--listen")?;
                listen_path = Some(parse_unix_listen_addr(&raw)?);
            }
            Arg::Long("socket") => {
                let raw = take_flag_value(&mut parser, "--socket")?;
                if raw.is_empty() {
                    return Err(WorkerDataError::InvalidConfig(
                        "--socket path must not be empty".into(),
                    ));
                }
                listen_path = Some(PathBuf::from(raw));
            }
            Arg::Long("ring-capacity") => {
                let raw = take_flag_value(&mut parser, "--ring-capacity")?;
                ring_capacity = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!("invalid --ring-capacity {raw:?}: {e}"))
                })?;
            }
            Arg::Long("max-msg-len") => {
                let raw = take_flag_value(&mut parser, "--max-msg-len")?;
                max_msg_len = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!("invalid --max-msg-len {raw:?}: {e}"))
                })?;
            }
            Arg::Long("spin-iters") => {
                let raw = take_flag_value(&mut parser, "--spin-iters")?;
                spin_iters = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!("invalid --spin-iters {raw:?}: {e}"))
                })?;
                spin_policy = SpinPolicy::Iters(spin_iters);
            }
            Arg::Long("default-ring-entries") => {
                let raw = take_flag_value(&mut parser, "--default-ring-entries")?;
                default_ring_capacity = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!(
                        "invalid --default-ring-entries {raw:?}: {e}"
                    ))
                })?;
            }
            Arg::Long("default-queue-entries") => {
                let raw = take_flag_value(&mut parser, "--default-queue-entries")?;
                default_queue_capacity = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!(
                        "invalid --default-queue-entries {raw:?}: {e}"
                    ))
                })?;
            }
            Arg::Long("visibility-timeout-ms") => {
                let raw = take_flag_value(&mut parser, "--visibility-timeout-ms")?;
                visibility_timeout_ms = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!(
                        "invalid --visibility-timeout-ms {raw:?}: {e}"
                    ))
                })?;
            }
            Arg::Long("exit-after-ms") => {
                let raw = take_flag_value(&mut parser, "--exit-after-ms")?;
                exit_after_ms = Some(raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!("invalid --exit-after-ms {raw:?}: {e}"))
                })?);
            }
            Arg::Long("data-addr") => {
                let raw = take_flag_value(&mut parser, "--data-addr")?;
                data_addr_specs.push(raw);
            }
            Arg::Long("tls-cert") => {
                tls_cert = Some(take_flag_value(&mut parser, "--tls-cert")?);
            }
            Arg::Long("tls-key") => {
                tls_key = Some(take_flag_value(&mut parser, "--tls-key")?);
            }
            Arg::Long("tls-trust-bundle") => {
                tls_trust_bundle = Some(take_flag_value(&mut parser, "--tls-trust-bundle")?);
            }
            Arg::Long("tls-trust-domain") => {
                tls_trust_domain = Some(take_flag_value(&mut parser, "--tls-trust-domain")?);
            }
            Arg::Long("tls-region") => {
                tls_region = Some(take_flag_value(&mut parser, "--tls-region")?);
            }
            Arg::Long("tls-shard") => {
                tls_shard = Some(take_flag_value(&mut parser, "--tls-shard")?);
            }
            Arg::Long("tls-server-name") => {
                tls_server_name = Some(take_flag_value(&mut parser, "--tls-server-name")?);
            }
            Arg::Long("tls-reload-interval-ms") => {
                let raw = take_flag_value(&mut parser, "--tls-reload-interval-ms")?;
                tls_reload_interval_ms = Some(raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!(
                        "invalid --tls-reload-interval-ms {raw:?}: {e}"
                    ))
                })?);
            }
            other => {
                return Err(WorkerDataError::InvalidConfig(format!(
                    "unknown CLI argument: {} (try --help)",
                    other.unexpected()
                )));
            }
        }
    }

    let listen_path = listen_path.ok_or_else(|| {
        WorkerDataError::InvalidConfig("missing required --listen unix://<PATH> argument".into())
    })?;

    let data_endpoints = if data_addr_specs.is_empty() {
        Vec::new()
    } else {
        parse_endpoint_list(&data_addr_specs)?
    };

    let any_tls_flag = tls_cert.is_some()
        || tls_key.is_some()
        || tls_trust_bundle.is_some()
        || tls_trust_domain.is_some()
        || tls_region.is_some()
        || tls_shard.is_some()
        || tls_server_name.is_some()
        || tls_reload_interval_ms.is_some();

    let tls = if any_tls_flag {
        if data_endpoints.is_empty() {
            return Err(WorkerDataError::InvalidConfig(
                "--tls-* flags require at least one --data-addr TCP endpoint".into(),
            ));
        }
        if data_endpoints
            .iter()
            .any(|ep| matches!(ep, UpstreamEndpoint::Unix(_)))
        {
            return Err(WorkerDataError::InvalidConfig(
                "--tls-* flags cannot be used with unix:// --data-addr endpoints".into(),
            ));
        }

        let cert = tls_cert.ok_or_else(|| {
            WorkerDataError::InvalidConfig(
                "incomplete mTLS configuration: missing --tls-cert (requires --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region)".into(),
            )
        })?;
        let key = tls_key.ok_or_else(|| {
            WorkerDataError::InvalidConfig(
                "incomplete mTLS configuration: missing --tls-key (requires --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region)".into(),
            )
        })?;
        let trust_bundle = tls_trust_bundle.ok_or_else(|| {
            WorkerDataError::InvalidConfig(
                "incomplete mTLS configuration: missing --tls-trust-bundle (requires --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region)".into(),
            )
        })?;
        let trust_domain = tls_trust_domain.ok_or_else(|| {
            WorkerDataError::InvalidConfig(
                "incomplete mTLS configuration: missing --tls-trust-domain (requires --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region)".into(),
            )
        })?;
        let region = tls_region.ok_or_else(|| {
            WorkerDataError::InvalidConfig(
                "incomplete mTLS configuration: missing --tls-region (requires --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region)".into(),
            )
        })?;

        if cert.trim().is_empty() {
            return Err(WorkerDataError::InvalidConfig(
                "--tls-cert path must not be empty".into(),
            ));
        }
        if key.trim().is_empty() {
            return Err(WorkerDataError::InvalidConfig(
                "--tls-key path must not be empty".into(),
            ));
        }
        if trust_bundle.trim().is_empty() {
            return Err(WorkerDataError::InvalidConfig(
                "--tls-trust-bundle path must not be empty".into(),
            ));
        }
        if trust_domain.trim().is_empty() || trust_domain.trim() != trust_domain {
            return Err(WorkerDataError::InvalidConfig(
                "--tls-trust-domain must be non-empty without leading or trailing whitespace"
                    .into(),
            ));
        }
        if region.trim().is_empty() || region.trim() != region {
            return Err(WorkerDataError::InvalidConfig(
                "--tls-region must be non-empty without leading or trailing whitespace".into(),
            ));
        }

        let shard = tls_shard.unwrap_or_else(|| DEFAULT_DATA_SVID_SHARD.to_owned());
        if shard.trim().is_empty() || shard.trim() != shard {
            return Err(WorkerDataError::InvalidConfig(
                "--tls-shard must be non-empty without leading or trailing whitespace".into(),
            ));
        }

        let server_name =
            tls_server_name.unwrap_or_else(|| DEFAULT_DATA_TLS_SERVER_NAME.to_owned());
        let _ = parse_server_name(&server_name)?;

        Some(DataRelayTlsCliConfig {
            cert_path: PathBuf::from(cert),
            key_path: PathBuf::from(key),
            trust_bundle_path: PathBuf::from(trust_bundle),
            trust_domain,
            region,
            shard,
            server_name,
            reload_interval_ms: tls_reload_interval_ms.unwrap_or(DEFAULT_SVID_RELOAD_INTERVAL_MS),
        })
    } else {
        None
    };

    Ok(CliParseOutcome::Run(Box::new(DataRelayCliArgs {
        listen_path,
        ring_capacity,
        max_msg_len,
        spin_iters,
        spin_policy,
        default_ring_capacity,
        default_queue_capacity,
        visibility_timeout_ms,
        exit_after_ms,
        data_endpoints,
        tls,
    })))
}

/// CLI / worker-personality entry point (`rvisor-worker --personality data` and standalone
/// `rvisor-worker-data`), matching `rvisor_worker_pager::run_pager_main`.
pub fn run_data_relay_main(args: &[String]) -> Result<(), WorkerDataError> {
    let cli = match parse_cli_args(args)? {
        CliParseOutcome::Help => {
            println!(
                "rvisor-worker-data ({BINARY_VERSION_TAG})\n\n\
                 USAGE:\n  \
                 rvisor-worker-data --listen unix://<PATH> [--ring-capacity <BYTES>]\n                     \
                 [--max-msg-len <BYTES>] [--spin-iters <N>]\n                     \
                 [--default-ring-entries <N>] [--default-queue-entries <N>]\n                     \
                 [--visibility-timeout-ms <MS>] [--exit-after-ms <MS>]\n                     \
                 [--data-addr <HOST:PORT[,...]|unix:///PATH>]...\n                     \
                 [--tls-cert <PEM> --tls-key <PEM> --tls-trust-bundle <PEM>\n                      \
                  --tls-trust-domain <DOMAIN> --tls-region <REGION>\n                      \
                  [--tls-shard <SHARD>] [--tls-server-name <SNI>]\n                      \
                  [--tls-reload-interval-ms <MS>]]\n\n\
                 --tls-reload-interval-ms <MS>  SVID PEM hot-reload poll interval in ms (default: {DEFAULT_SVID_RELOAD_INTERVAL_MS}, 0 disables; SIGHUP always reloads)"
            );
            return Ok(());
        }
        CliParseOutcome::Version => {
            println!(
                "{}",
                format_version("rvisor-worker-data", BINARY_VERSION_TAG)
            );
            return Ok(());
        }
        CliParseOutcome::Run(cli) => cli,
    };

    let ring_cfg =
        RingConfig::new(cli.ring_capacity, cli.max_msg_len)?.with_spin_iters(cli.spin_iters);
    let defaults = WorkerDataConfig::default();
    let cfg = WorkerDataConfig {
        ring_config: RingPairConfig::symmetric(ring_cfg),
        ring_spin_policy: cli.spin_policy,
        default_ring_capacity: cli.default_ring_capacity,
        max_ring_capacity: defaults.max_ring_capacity.max(cli.default_ring_capacity),
        default_queue_capacity: cli.default_queue_capacity,
        max_queue_capacity: defaults.max_queue_capacity.max(cli.default_queue_capacity),
        default_visibility_timeout: Duration::from_millis(cli.visibility_timeout_ms),
        ..defaults
    };

    let mut daemon = WorkerDataDaemon::new(cfg)?;
    let mut _tls_reloader = None;
    if !cli.data_endpoints.is_empty() {
        let mut relay = SocketDataUpstreamRelay::new_cluster(cli.data_endpoints)?;
        if let Some(tls) = cli.tls {
            let paths = SvidPemPaths::new(
                &tls.cert_path,
                &tls.key_path,
                &tls.trust_bundle_path,
                &tls.trust_domain,
            );
            let loaded = ServicePemBootstrap::load_from_paths(paths.clone(), &tls.trust_domain, "")
                .map_err(|e| map_service_mtls_error(&paths, e))?;
            let reloader = loaded.reloader();
            let client_cfg = build_data_upstream_client_tls(
                Arc::clone(&loaded.resolver),
                loaded.trust_bundle.clone(),
                &tls.trust_domain,
                &tls.region,
                Some(&tls.shard),
            )?;
            let server_name = parse_server_name(&tls.server_name)?;
            relay = relay.with_tls_config(client_cfg, server_name)?;
            let relay = Arc::new(relay);
            _tls_reloader = Some(spawn_tls_reloader(
                reloader,
                Arc::clone(&relay),
                tls.reload_interval_ms,
            )?);
            daemon = daemon.with_upstream_relay(relay);
        } else {
            daemon = daemon.with_upstream_relay(Arc::new(relay));
        }
    }

    let handle = daemon.start_unix(&cli.listen_path)?;

    if let Some(ms) = cli.exit_after_ms {
        let deadline = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            thread::sleep(remaining.min(Duration::from_millis(20)));
        }
    } else {
        // Run until stdin closes (standard supervisor lifecycle when spawned by rvisor-worker).
        let mut buf = [0u8; 16];
        let stdin = std::io::stdin();
        loop {
            match std::io::Read::read(&mut stdin.lock(), &mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }

    handle.shutdown();
    Ok(())
}

fn parse_unix_listen_addr(raw: &str) -> Result<PathBuf, WorkerDataError> {
    let path_str = if let Some(rest) = raw.strip_prefix("unix://") {
        rest
    } else if raw.contains("://") {
        return Err(WorkerDataError::InvalidConfig(format!(
            "unsupported listen scheme in {raw:?}: expected unix://<PATH>"
        )));
    } else {
        raw
    };
    if path_str.is_empty() {
        return Err(WorkerDataError::InvalidConfig(
            "listen Unix socket path must not be empty".into(),
        ));
    }
    Ok(PathBuf::from(path_str))
}

fn take_flag_value(parser: &mut Parser, flag: &str) -> Result<String, WorkerDataError> {
    parser
        .value()
        .and_then(ValueExt::string)
        .map_err(|e| WorkerDataError::InvalidConfig(format!("flag {flag}: {e}")))
}
